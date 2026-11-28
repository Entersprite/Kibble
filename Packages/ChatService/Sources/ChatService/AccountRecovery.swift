import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum AccountRecovery {
    enum Restore {
        case inactive, start, remove, eraseAuthentication
    }

    enum AuthenticationAction {
        case beginErasure, resumeErasure, alreadyRequired, restartRuntime
    }

    enum Incident {
        case ignore, deferUntilChangeFinishes, eraseAuthentication, stopRuntime
    }

    enum Cleanup {
        case authentication, removal(forgetSettings: Bool)
    }

    enum Step: UInt8 {
        case drainRuntime = 1
        case confirmAuthenticationIntent = 2
        case retireCredentials = 3
        case eraseTransfers = 4
        case eraseProjection = 5
        case requireSignIn = 6
        case commitRemovalIntent = 7
        case finishLinks = 8
        case forgetSettings = 9
        case completeRemoval = 10
    }

    static func restore(_ record: AccountRecord) -> Restore {
        switch Int(kibble_account_restore(state(record), record.isEnabled, record.isRemoving)) {
        case KIBBLE_RESTORE_START: .start
        case KIBBLE_RESTORE_REMOVE: .remove
        case KIBBLE_RESTORE_ERASE_AUTHENTICATION: .eraseAuthentication
        default: .inactive
        }
    }

    static func authentication(
        _ record: AccountRecord, signOut: Bool, busy: Bool
    ) throws -> AuthenticationAction {
        switch Int(kibble_account_authentication_action(state(record), signOut, record.isRemoving, busy)) {
        case KIBBLE_ACCOUNT_BEGIN_ERASURE: return .beginErasure
        case KIBBLE_ACCOUNT_RESUME_ERASURE: return .resumeErasure
        case KIBBLE_ACCOUNT_ALREADY_REQUIRED: return .alreadyRequired
        case KIBBLE_ACCOUNT_RESTART_RUNTIME: return .restartRuntime
        case KIBBLE_ACCOUNT_CLEANUP_PENDING: throw ServiceFailure.accountCleanupPending
        case KIBBLE_ACCOUNT_OVERLOADED: throw ServiceFailure.overloaded
        case KIBBLE_ACCOUNT_UNSUPPORTED: throw ServiceFailure.unsupportedOperation
        default: throw ServiceFailure.internalFailure
        }
    }

    static func canErase(_ record: AccountRecord, generation: String, changing: Bool) -> Bool {
        kibble_account_can_erase_authentication(
            state(record), record.isRemoving, changing, record.credentialGeneration == generation
        )
    }

    static func steps(_ plan: Cleanup) throws -> [Step] {
        let removing: Bool
        let forgetSettings: Bool
        switch plan {
        case .authentication: (removing, forgetSettings) = (false, false)
        case let .removal(forget): (removing, forgetSettings) = (true, forget)
        }
        var result: [Step] = []
        for index in UInt8(0) ... UInt8.max {
            let code = kibble_account_cleanup_step(removing, forgetSettings, index)
            if code == 0 { return result }
            guard let step = Step(rawValue: code) else { throw ServiceFailure.internalFailure }
            result.append(step)
        }
        throw ServiceFailure.internalFailure
    }

    private static func state(_ record: AccountRecord) -> UInt8 {
        ServiceAdmission.authenticationCode(record.authenticationState)
    }
}

extension ChatService {
    func recoveryIncident(
        _ record: AccountRecord, generation: String, instanceID: UUID, fault: RuntimeFault
    ) -> AccountRecovery.Incident {
        let facts = KibbleAccountIncidentFacts(
            shutting_down: shuttingDown, removing: record.isRemoving,
            generation_matches: record.credentialGeneration == generation,
            instance_matches: runtimes[record.id]?.instanceID == instanceID,
            maintaining: maintenance[record.id] != nil, changing: changing.contains(record.id),
            authentication_fault: fault == .authentication
        )
        return switch Int(kibble_account_runtime_incident(facts)) {
        case KIBBLE_INCIDENT_DEFER: .deferUntilChangeFinishes
        case KIBBLE_INCIDENT_ERASE_AUTHENTICATION: .eraseAuthentication
        case KIBBLE_INCIDENT_STOP_RUNTIME: .stopRuntime
        default: .ignore
        }
    }
}
