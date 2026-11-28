import ChatAPI
import ChatKit
import Foundation
internal import KibbleServiceFFI

enum ClientInterestCore {
    enum AttachmentPlan { case install, replace, renew }

    private static let timing = kibble_client_interest_timing()
    static let lease = Duration.seconds(timing.lease_seconds)
    static let fence = Duration.seconds(timing.fence_seconds)
    static let typing = Duration.seconds(timing.typing_seconds)
    static let leaseSeconds = TimeInterval(timing.lease_seconds)

    static func nextRevision(_ revision: UInt64) -> UInt64? {
        let next = kibble_client_interest_next_revision(revision)
        return next == 0 ? nil : next
    }

    static func stamp(_ raw: String?, deadline: Date?) throws -> UInt64 {
        guard var raw, let deadline else { throw ServiceFailure.invalidRequest }
        let remaining = deadline.timeIntervalSinceNow
        let stamp = raw.withUTF8 { bytes in
            kibble_client_interest_stamp(bytes.baseAddress, bytes.count, remaining)
        }
        guard stamp != 0 else { throw ServiceFailure.invalidRequest }
        return stamp
    }

    static func attach(
        _ generation: UInt64, existing: ClientInterestSlot?, retained: Int, leased: Int
    ) throws -> AttachmentPlan {
        let decision = kibble_client_interest_attach(
            generation, existing?.generation ?? 0, existing != nil,
            existing?.lease != nil, retained, leased
        )
        switch Int(decision) {
        case KIBBLE_CLIENT_ATTACH_INSTALL: return .install
        case KIBBLE_CLIENT_ATTACH_REPLACE: return .replace
        case KIBBLE_CLIENT_ATTACH_RENEW: return .renew
        case KIBBLE_CLIENT_ATTACH_EXPIRED: throw ServiceFailure.clientAttachmentExpired
        case KIBBLE_CLIENT_ATTACH_OVERLOADED: throw ServiceFailure.overloaded
        default: throw ServiceFailure.internalFailure
        }
    }

    static func expiry(
        _ slot: ClientInterestSlot, at now: ContinuousClock.Instant
    ) -> (retireLease: Bool, forgetSession: Bool) {
        let expiry = kibble_client_interest_expiry(
            slot.lease != nil, slot.lease.map { $0.expires <= now } ?? false, slot.retainedUntil <= now
        )
        return (expiry.retire_lease, expiry.forget_session)
    }

    static func shouldApplyHint(
        _ command: ChatCommand, sequence: UInt64, scope: ClientHintScope, lease: ClientInterestLease
    ) throws -> Bool {
        let previous = lease.hints[scope]
        let sameCommand = previous.map { $0.sequence == sequence && $0.command == command } ?? false
        let decision = kibble_client_interest_hint(
            sequence, previous?.sequence ?? 0, previous != nil, sameCommand, lease.hints.count
        )
        switch Int(decision) {
        case KIBBLE_CLIENT_HINT_APPLY: return true
        case KIBBLE_CLIENT_HINT_IGNORE: return false
        case KIBBLE_CLIENT_HINT_CONFLICT: throw ServiceFailure.operationConflict
        case KIBBLE_CLIENT_HINT_OVERLOADED: throw ServiceFailure.overloaded
        default: throw ServiceFailure.internalFailure
        }
    }
}
