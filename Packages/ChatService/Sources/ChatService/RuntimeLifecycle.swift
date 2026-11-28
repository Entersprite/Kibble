import ChatAPI
import ChatKit
import Foundation
internal import KibbleServiceFFI

struct RuntimeEpoch: Equatable, Sendable {
    fileprivate let owner: UUID
    fileprivate let generation: UInt64
}

/// The account actor owns the Rust snapshot and performs its transitions serially.
struct RuntimeLifecycle {
    enum Stop {
        case begin, wait, finished
    }

    enum StartupFailure {
        case report, quarantine, retry(Duration)
    }

    private var state = kibble_runtime_new()
    private let owner: UUID

    init(owner: UUID) {
        self.owner = owner
    }

    var epoch: RuntimeEpoch { RuntimeEpoch(owner: owner, generation: state.epoch) }
    var stopped: Bool { state.stopped }
    var quarantined: Bool { state.quarantined }

    mutating func beginStartup() -> RuntimeEpoch? {
        transition(KIBBLE_RUNTIME_START) == KIBBLE_RUNTIME_PROCEED ? epoch : nil
    }

    mutating func beginQuarantine() -> Bool {
        transition(KIBBLE_RUNTIME_QUARANTINE) == KIBBLE_RUNTIME_PROCEED
    }

    mutating func beginStop() -> Stop {
        switch transition(KIBBLE_RUNTIME_STOP) {
        case KIBBLE_RUNTIME_PROCEED: .begin
        case KIBBLE_RUNTIME_WAIT_FOR_DRAIN: .wait
        default: .finished
        }
    }

    mutating func didDrain() {
        _ = transition(KIBBLE_RUNTIME_DRAINED)
    }

    private mutating func transition(_ command: Int) -> Int {
        let result = kibble_runtime_transition(state, UInt8(command))
        state = result.state
        return Int(result.decision)
    }

    func accepts(_ epoch: RuntimeEpoch) -> Bool {
        access(epoch, transport: false) == KIBBLE_RUNTIME_READY
    }

    func requireAccess(_ epoch: RuntimeEpoch, transport: Bool = false) throws {
        switch access(epoch, transport: transport) {
        case KIBBLE_RUNTIME_READY: return
        case KIBBLE_RUNTIME_CLEANUP_PENDING: throw ServiceFailure.accountCleanupPending
        default: throw ServiceFailure.accountDisabled
        }
    }

    private func access(_ epoch: RuntimeEpoch, transport: Bool) -> Int {
        Int(kibble_runtime_access(state, epoch.generation, epoch.owner == owner, transport))
    }

    static func startupFailure(_ error: any Error, installed: Bool, attempt: Int) -> StartupFailure {
        let plan = kibble_runtime_startup_failure(installed, UInt64(attempt), errorFacts(error as? ChatError))
        switch Int(plan.action) {
        case KIBBLE_STARTUP_QUARANTINE: return .quarantine
        case KIBBLE_STARTUP_RETRY:
            return .retry(Duration(
                secondsComponent: plan.wait.seconds, attosecondsComponent: plan.wait.attoseconds
            ))
        default: return .report
        }
    }

    static func acceptsProviderEvent(_ event: ChatEvent, accountMember: Member.ID) -> Bool {
        switch event {
        case let .backendError(error):
            kibble_runtime_accepts_provider_signal(
                UInt8(KIBBLE_PROVIDER_BACKEND_ERROR), errorFacts(error), true
            )
        case let .resourceSyncChanged(status):
            kibble_runtime_accepts_provider_signal(
                UInt8(KIBBLE_PROVIDER_RESOURCE_ERROR), errorFacts(status.error), true
            )
        case let .selfIdentified(member):
            kibble_runtime_accepts_provider_signal(
                UInt8(KIBBLE_PROVIDER_IDENTITY), KibbleProviderError(), member.id == accountMember
            )
        default: true
        }
    }

    static func reconciliationDelay(after error: any Error, attempt: Int) -> Duration? {
        let delay = kibble_runtime_reconciliation_delay(attempt, error as? ServiceFailure == .overloaded)
        return delay == 0 ? nil : .milliseconds(Int64(delay))
    }

    private static func errorFacts(_ error: ChatError?) -> KibbleProviderError {
        var facts = KibbleProviderError()
        switch error {
        case .notAuthenticated: facts.kind = UInt8(KIBBLE_PROVIDER_ERROR_NOT_AUTHENTICATED)
        case .sessionExpired: facts.kind = UInt8(KIBBLE_PROVIDER_ERROR_SESSION_EXPIRED)
        case .transport: facts.kind = UInt8(KIBBLE_PROVIDER_ERROR_TRANSPORT)
        case let .server(status, _):
            facts.kind = UInt8(KIBBLE_PROVIDER_ERROR_SERVER)
            facts.status = Int64(status)
        case let .rateLimited(after):
            facts.kind = UInt8(KIBBLE_PROVIDER_ERROR_RATE_LIMITED)
            let delay = (after ?? .zero).components
            facts.retry_after = KibbleRetryDelay(seconds: delay.seconds, attoseconds: delay.attoseconds)
        default: break
        }
        return facts
    }
}
