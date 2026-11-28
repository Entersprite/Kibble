import ChatAPI
import Foundation
internal import KibbleServiceFFI

struct AccountWatchHandle: Sendable {
    let slot: Int
    let ticket: UInt64
}

struct AccountStateSubscriber {
    let context: ServiceSessionContext
    let continuation: AsyncThrowingStream<Data, any Error>.Continuation
}

/// One service actor owns the registry, its backing slots and continuations.
final class AccountWatchers {
    private var registry: KibbleAccountWatch
    private var slots: [UInt64] = []
    private var subscribers: [Int: AccountStateSubscriber] = [:]

    init(limit: Int) {
        registry = kibble_account_watch_new(max(0, limit))
    }

    var count: Int { subscribers.count }

    func plan() throws -> KibbleAccountWatchPlan {
        let plan = slots.withUnsafeBufferPointer { slots in
            kibble_account_watch_plan(&registry, slots.baseAddress, slots.count)
        }
        guard plan.buffer > 0 else { throw ServiceFailure.overloaded }
        return plan
    }

    func register(
        _ subscriber: AccountStateSubscriber, plan: KibbleAccountWatchPlan
    ) throws -> AccountWatchHandle {
        if plan.slot == slots.count {
            slots.append(0)
        }
        let ticket = kibble_account_watch_register(&registry, plan.slot, &slots[plan.slot])
        guard ticket != 0 else { throw ServiceFailure.overloaded }
        subscribers[plan.slot] = subscriber
        return AccountWatchHandle(slot: plan.slot, ticket: ticket)
    }

    func remove(_ handle: AccountWatchHandle) {
        guard slots.indices.contains(handle.slot),
              kibble_account_watch_remove(&slots[handle.slot], handle.ticket) else { return }
        subscribers[handle.slot] = nil
    }

    func publish(_ encode: (ServiceSessionContext) throws -> Data) {
        for (slot, ticket) in slots.enumerated() where ticket != 0 {
            guard let subscriber = subscribers[slot] else { continue }
            do {
                try subscriber.continuation.yield(encode(subscriber.context))
            } catch {
                subscriber.continuation.finish(throwing: error)
            }
        }
    }

    func finishAll() {
        for subscriber in subscribers.values {
            subscriber.continuation.finish()
        }
        subscribers.removeAll()
        slots.removeAll()
    }
}
