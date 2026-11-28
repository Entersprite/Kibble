import Foundation
import Synchronization
internal import KibbleServiceFFI

/// Whether a person is waiting for provider work. History reads of one
/// conversation share one, so a request that joins a queued background read
/// raises that read instead of waiting behind other background work.
final class WorkUrgency: Sendable {
    private let waiters: Mutex<Int>

    init(interactive: Bool = false) {
        waiters = Mutex(interactive ? 1 : 0)
    }

    var isInteractive: Bool {
        waiters.withLock { $0 > 0 }
    }

    func raise() {
        waiters.withLock { $0 += 1 }
    }

    func lower() {
        waiters.withLock { $0 = max(0, $0 - 1) }
    }
}

/// Admission across accounts. Canceled queued startup work never constructs
/// a provider; an admitted noncooperative operation keeps its slot until it settles.
///
/// Interactive work, which a person is waiting for, goes ahead of queued
/// background work; each kind is first come, first served. It may also use
/// `interactiveReserve` slots, per owner and overall, that background work
/// never holds. A queued background waiter that could have started is passed
/// over at most `maximumBypasses` times, so background work cannot starve.
actor AccountWorkAdmission {
    private struct Waiter {
        let owner: UUID
        let urgency: WorkUrgency?
        let continuation: CheckedContinuation<Void, any Error>
        var bypasses = 0
    }

    private struct Admitted {
        let owner: UUID
        let background: Bool
    }

    private let limits: KibbleWorkLimits
    private var active: [UUID: Admitted] = [:]
    private var ownerCounts: [UUID: Int] = [:]
    private var backgroundCounts: [UUID: Int] = [:]
    private var backgroundCount = 0
    private var order: [UUID] = []
    private var waiting: [UUID: Waiter] = [:]
    var activeCount: Int {
        active.count
    }

    var waitingCount: Int {
        waiting.count
    }

    init(limit: Int, perOwnerLimit: Int? = nil, interactiveReserve: Int = 0, maximumBypasses: Int = 4) {
        limits = kibble_work_limits(
            max(0, limit), max(0, perOwnerLimit ?? limit), max(0, interactiveReserve), max(0, maximumBypasses)
        )
    }

    func acquire(
        _ id: UUID, owner: UUID? = nil, cancellable: Bool = true, urgency: WorkUrgency? = nil
    ) async throws {
        if cancellable {
            try Task.checkCancellation()
        }
        let owner = owner ?? id
        let interactive = urgency?.isInteractive == true
        // Queued work whose urgency was raised since it last checked goes first.
        admitWaiters()
        if admits(owner, interactive: interactive) {
            admit(id, owner: owner, interactive: interactive)
            return
        }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<
                Void,
                any Error
            >) in
                if cancellable, Task.isCancelled {
                    continuation.resume(throwing: CancellationError()); return
                }
                order.append(id)
                waiting[id] = Waiter(owner: owner, urgency: urgency, continuation: continuation)
            }
        } onCancel: {
            if cancellable {
                Task { await self.cancel(id) }
            }
        }
    }

    func release(_ id: UUID) {
        guard let admitted = active.removeValue(forKey: id) else { return }
        ownerCounts[admitted.owner] = Self.decremented(ownerCounts[admitted.owner])
        if admitted.background {
            backgroundCounts[admitted.owner] = Self.decremented(backgroundCounts[admitted.owner])
            backgroundCount -= 1
        }
        admitWaiters()
    }

    /// Queued work may have become interactive: admit whatever can start now.
    func urgencyRaised() {
        admitWaiters()
    }

    /// Mandatory cleanup remains admitted even if its caller was canceled.
    func cleanup(_ operation: @Sendable () async -> Void) async {
        let id = UUID()
        try? await acquire(id, cancellable: false)
        await operation()
        release(id)
    }

    private func cancel(_ id: UUID) {
        guard let waiter = waiting.removeValue(forKey: id) else { return }
        order.removeAll { $0 == id }
        waiter.continuation.resume(throwing: CancellationError())
    }

    private func admits(_ owner: UUID, interactive: Bool) -> Bool {
        kibble_work_admits(limits, usage, KibbleWorkUsage(
            active: ownerCounts[owner, default: 0], background: backgroundCounts[owner, default: 0]
        ), interactive)
    }

    private var usage: KibbleWorkUsage {
        KibbleWorkUsage(active: active.count, background: backgroundCount)
    }

    private func admit(_ id: UUID, owner: UUID, interactive: Bool) {
        active[id] = Admitted(owner: owner, background: !interactive)
        ownerCounts[owner, default: 0] += 1
        if !interactive {
            backgroundCounts[owner, default: 0] += 1
            backgroundCount += 1
        }
    }

    private func admitWaiters() {
        while !order.isEmpty {
            let next = nextWaiter()
            guard next.found else { return }
            if next.did_bypass {
                waiting[order[next.bypassed]]?.bypasses += 1
            }
            let id = order.remove(at: next.index)
            guard let waiter = waiting.removeValue(forKey: id) else { continue }
            admit(id, owner: waiter.owner, interactive: next.interactive)
            waiter.continuation.resume()
        }
    }

    private func nextWaiter() -> KibbleWorkSelection {
        let snapshot = QueueSnapshot(
            order: order, waiting: waiting, ownerCounts: ownerCounts, backgroundCounts: backgroundCounts
        )
        defer { withExtendedLifetime(snapshot) {} }
        let context = Unmanaged.passUnretained(snapshot).toOpaque()
        return kibble_work_select(limits, usage, order.count, context) { context, index in
            guard let context else { return KibbleWorkWaiter() }
            let snapshot = Unmanaged<QueueSnapshot>.fromOpaque(context).takeUnretainedValue()
            return snapshot.facts(at: index)
        }
    }

    private final class QueueSnapshot {
        private let order: [UUID]
        private let waiting: [UUID: Waiter]
        private let ownerCounts: [UUID: Int]
        private let backgroundCounts: [UUID: Int]

        init(
            order: [UUID], waiting: [UUID: Waiter], ownerCounts: [UUID: Int], backgroundCounts: [UUID: Int]
        ) {
            self.order = order
            self.waiting = waiting
            self.ownerCounts = ownerCounts
            self.backgroundCounts = backgroundCounts
        }

        func facts(at index: Int) -> KibbleWorkWaiter {
            guard let waiter = waiting[order[index]] else { return KibbleWorkWaiter() }
            return KibbleWorkWaiter(
                owner: KibbleWorkUsage(
                    active: ownerCounts[waiter.owner, default: 0],
                    background: backgroundCounts[waiter.owner, default: 0]
                ),
                bypasses: waiter.bypasses, interactive: waiter.urgency?.isInteractive == true, present: true
            )
        }
    }

    private static func decremented(_ count: Int?) -> Int? {
        guard let count, count > 1 else { return nil }
        return count - 1
    }
}
