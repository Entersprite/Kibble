import ChatAPI
import Foundation
import KibbleHostFFI

struct NativeNotificationTarget: Codable, Equatable, Sendable {
    let account: ConnectedAccountID
    let revision: ServiceAccountRevision
    let generation: UInt64
}

struct NativeNotificationPoll: Decodable, Sendable {
    struct Delivery: Decodable, Sendable {
        let sequence: Int64
        let frame: HostNotificationFrame
    }

    let delivery: Delivery?
    let more: Bool
}

struct NativeNotificationRequest: Encodable, Sendable {
    struct Visibility: Encodable, Sendable {
        let conversation: String?
        let thread: String?
        let paused: Bool

        init(_ state: NotificationDeviceState) {
            conversation = state.conversation?.rawValue
            thread = state.thread?.rawValue
            paused = state.paused
        }
    }

    let operation: String
    var target: NativeNotificationTarget?
    var visibility: Visibility?
    var sequence: Int64?
}

/// Rust retains the callback context until the port closes. Wakeups are
/// coalesced and the callback never calls back into the service.
final class NativeNotificationWake: Sendable {
    private let continuation: AsyncStream<Void>.Continuation

    init(_ continuation: AsyncStream<Void>.Continuation) {
        self.continuation = continuation
    }

    func retain() -> KibbleHostNotificationCallbacks {
        KibbleHostNotificationCallbacks(
            user: Unmanaged.passRetained(self).toOpaque(),
            wake: { user in
                guard let user else { return }
                Unmanaged<NativeNotificationWake>.fromOpaque(user).takeUnretainedValue().wake()
            },
            release: { user in
                guard let user else { return }
                Unmanaged<NativeNotificationWake>.fromOpaque(user).takeRetainedValue().finish()
            }
        )
    }

    private func wake() {
        continuation.yield(())
    }

    private func finish() {
        continuation.finish()
    }
}

@MainActor
final class NativeNotificationPump {
    private let endpoint: NativeServiceEndpoint
    private let platform: LocalServiceNotificationHost
    private var worker: Task<Void, Never>?
    private var targets: [ConnectedAccountID: NativeNotificationTarget] = [:]

    init(endpoint: NativeServiceEndpoint, platform: LocalServiceNotificationHost) {
        self.endpoint = endpoint
        self.platform = platform
    }

    func start() async throws {
        let wakeups = try await endpoint.registerNotifications(device: platform.deviceID)
        worker = Task { [weak self] in
            for await _ in wakeups {
                guard let self, !Task.isCancelled else { break }
                await self.processWake()
            }
        }
    }

    func stop() async {
        worker?.cancel()
        await worker?.value
        worker = nil
        await endpoint.unregisterNotifications()
        for target in targets.values {
            await platform.clear(account: target.account, revision: target.revision)
        }
        targets.removeAll()
    }

    private func processWake() async {
        while !Task.isCancelled {
            do {
                if try await drain() { continue }
                return
            } catch {
                do { try await Task.sleep(for: .seconds(1)) } catch { return }
            }
        }
    }

    private func drain() async throws -> Bool {
        let available = try await endpoint.notificationTargets()
        let current = Dictionary(uniqueKeysWithValues: available.map { ($0.account, $0) })
        for target in targets.values where current[target.account] != target {
            await platform.clear(account: target.account, revision: target.revision)
        }
        targets = current
        var pending = false
        var failure: (any Error)?
        for target in available {
            try Task.checkCancellation()
            do {
                if try await deliver(target) { pending = true }
            } catch {
                if (error as? ServiceFailure) == .staleAccount {
                    pending = true
                } else {
                    failure = error
                }
            }
        }
        if let failure { throw failure }
        return pending
    }

    private func deliver(_ target: NativeNotificationTarget) async throws -> Bool {
        let state = platform.state(account: target.account)
        let result = try await endpoint.nextNotification(target, visibility: state)
        guard let delivery = result.delivery else { return result.more }
        guard delivery.frame.account == target.account, delivery.frame.revision == target.revision else {
            throw ServiceFailure.invalidResponse
        }
        try Task.checkCancellation()
        try await platform.deliver(ServiceCodec.encode(delivery.frame))
        try await endpoint.acknowledgeNotification(target, sequence: delivery.sequence)
        return true
    }
}
