import ChatAPI
import Foundation
internal import KibbleServiceFFI

struct SubscriptionHandle: Sendable {
    let ticket: UInt64
    let slot: UInt8
}

/// Owned by one account actor. Rust controls slots and their ownership;
/// the Swift dictionary holds the continuations for the registered slots.
final class ServiceSubscriptions {
    private typealias Continuation = AsyncThrowingStream<Data, any Error>.Continuation

    private var state = KibbleSubscriptions()
    private var continuations: [UInt8: Continuation] = [:]

    var isEmpty: Bool { state.active == 0 }

    func openPlan() throws -> (buffer: Int, replayLimit: Int) {
        let plan = kibble_subscriptions_plan(&state)
        guard plan.buffer > 0 else { throw ServiceFailure.overloaded }
        return (plan.buffer, plan.replay_limit)
    }

    func register(
        _ continuation: AsyncThrowingStream<Data, any Error>.Continuation, attachment: UUID?
    ) throws -> SubscriptionHandle {
        let owner = attachment.map(Self.attachmentFacts) ?? KibbleSubscriptionAttachment()
        let registered = kibble_subscriptions_register(&state, attachment != nil, owner)
        guard registered.ticket != 0 else { throw ServiceFailure.overloaded }
        continuations[registered.slot] = continuation
        return SubscriptionHandle(ticket: registered.ticket, slot: registered.slot)
    }

    func unsubscribe(_ handle: SubscriptionHandle) {
        let raw = KibbleSubscriptionHandle(ticket: handle.ticket, slot: handle.slot)
        if kibble_subscriptions_remove(&state, raw) {
            continuations[handle.slot] = nil
        }
    }

    func publish(_ bytes: Data) {
        for slot in Self.slots(in: state.active) {
            guard let subscriber = continuations[slot] else { continue }
            let delivery = Self.delivery(subscriber.yield(bytes))
            switch Int(kibble_subscriptions_delivery(&state, slot, UInt8(delivery))) {
            case KIBBLE_SUBSCRIPTION_REMOVE:
                continuations[slot] = nil
            case KIBBLE_SUBSCRIPTION_RESYNCHRONIZE:
                continuations.removeValue(forKey: slot)?.finish(
                    throwing: ServiceFailure.resynchronizationRequired
                )
            case KIBBLE_SUBSCRIPTION_END_INVALID:
                continuations.removeValue(forKey: slot)?.finish(throwing: ServiceFailure.invalidResponse)
            default:
                break
            }
        }
    }

    func closeAttachment(_ identity: UUID) {
        let closed = kibble_subscriptions_close_attachment(&state, Self.attachmentFacts(identity))
        finish(closed, error: .clientAttachmentExpired)
    }

    func finishAll(error: ServiceFailure) {
        let closed = kibble_subscriptions_drain(&state)
        finish(closed, error: error)
    }

    private func finish(_ mask: UInt64, error: ServiceFailure) {
        for slot in Self.slots(in: mask) {
            continuations.removeValue(forKey: slot)?.finish(throwing: error)
        }
    }

    private static func slots(in mask: UInt64) -> some Sequence<UInt8> {
        sequence(state: mask) { active -> UInt8? in
            guard active != 0 else { return nil }
            let slot = UInt8(active.trailingZeroBitCount)
            active &= active - 1
            return slot
        }
    }

    private static func attachmentFacts(_ identity: UUID) -> KibbleSubscriptionAttachment {
        withUnsafeBytes(of: identity.uuid) { bytes in
            KibbleSubscriptionAttachment(
                first: bytes.loadUnaligned(as: UInt64.self),
                second: bytes.loadUnaligned(fromByteOffset: 8, as: UInt64.self)
            )
        }
    }

    private static func delivery(_ result: Continuation.YieldResult) -> Int {
        switch result {
        case .enqueued: KIBBLE_SUBSCRIPTION_ENQUEUED
        case .dropped: KIBBLE_SUBSCRIPTION_DROPPED
        case .terminated: KIBBLE_SUBSCRIPTION_TERMINATED
        @unknown default: KIBBLE_SUBSCRIPTION_UNKNOWN_DELIVERY
        }
    }
}
