import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum ServiceAdmission {
    enum Route {
        case metadata, listAccounts, reorderAccounts, listAccountLinks, accountLink
        case account(AccountRoute)
    }

    enum AccountRoute {
        case retryRecovery, setEnabled, remove, signOut, policy, getOperation, runtime
    }

    enum OperationState {
        case unknown, accepted, dispatching, succeeded, failed
    }

    static func operationState(_ state: String) -> OperationState {
        var state = state
        let code = state.withUTF8 { kibble_service_operation_state($0.baseAddress, $0.count) }
        return switch Int(code) {
        case KIBBLE_OPERATION_ACCEPTED: .accepted
        case KIBBLE_OPERATION_DISPATCHING: .dispatching
        case KIBBLE_OPERATION_SUCCEEDED: .succeeded
        case KIBBLE_OPERATION_FAILED: .failed
        default: .unknown
        }
    }

    static func checkVersion(_ version: ServiceAPIVersion) throws {
        try check(kibble_service_check_version(
            UInt64(ServiceAPIVersion.current.major),
            UInt64(version.major)
        ))
    }

    static func checkAvailability(ready: Bool, deadline: Date?) throws {
        try check(kibble_service_check_availability(ready, deadline.map { $0 <= Date() } ?? false))
    }

    static func authenticationCode(_ state: String?) -> UInt8 {
        let code = switch state {
        case nil: KIBBLE_AUTH_AVAILABLE
        case "erasing": KIBBLE_AUTH_ERASING
        case "required": KIBBLE_AUTH_REQUIRED
        default: KIBBLE_AUTH_UNKNOWN
        }
        return UInt8(code)
    }

    static func control(_ operation: String, facts: KibbleAccountFacts) throws -> Route {
        var operation = operation
        let admission = operation.withUTF8 { kibble_service_route_control($0.baseAddress, $0.count, facts) }
        try check(admission.failure)
        guard let route = routes[Int(admission.route)] else { throw ServiceFailure.internalFailure }
        return route
    }

    private static let routes: [Int: Route] = [
        KIBBLE_SERVICE_METADATA: .metadata,
        KIBBLE_SERVICE_LIST_ACCOUNTS: .listAccounts,
        KIBBLE_SERVICE_REORDER_ACCOUNTS: .reorderAccounts,
        KIBBLE_SERVICE_LIST_ACCOUNT_LINKS: .listAccountLinks,
        KIBBLE_SERVICE_ACCOUNT_LINK: .accountLink,
        KIBBLE_SERVICE_RETRY_RECOVERY: .account(.retryRecovery),
        KIBBLE_SERVICE_SET_ENABLED: .account(.setEnabled),
        KIBBLE_SERVICE_REMOVE: .account(.remove),
        KIBBLE_SERVICE_SIGN_OUT: .account(.signOut),
        KIBBLE_SERVICE_POLICY: .account(.policy),
        KIBBLE_SERVICE_GET_OPERATION: .account(.getOperation),
        KIBBLE_SERVICE_RUNTIME: .account(.runtime)
    ]

    static func stream(ready: Bool, facts: KibbleAccountFacts) throws {
        try check(kibble_service_admit_stream(ready, facts))
    }

    static func binary(_ facts: KibbleAccountFacts) throws {
        try check(kibble_service_admit_binary(facts))
    }

    private static func check(_ status: UInt32) throws {
        guard Int(status) != KIBBLE_SERVICE_OK else { return }
        throw failures[Int(status)] ?? ServiceFailure.internalFailure
    }

    private static let failures: [Int: ServiceFailure] = [
        KIBBLE_SERVICE_INCOMPATIBLE_VERSION: .incompatibleVersion,
        KIBBLE_SERVICE_OVERLOADED: .overloaded,
        KIBBLE_SERVICE_DEADLINE_EXCEEDED: .deadlineExceeded,
        KIBBLE_SERVICE_ACCOUNT_REQUIRED: .accountRequired,
        KIBBLE_SERVICE_NOT_AUTHORIZED: .notAuthorized,
        KIBBLE_SERVICE_STALE_ACCOUNT: .staleAccount,
        KIBBLE_SERVICE_ACCOUNT_DISABLED: .accountDisabled,
        KIBBLE_SERVICE_ACCOUNT_CLEANUP_PENDING: .accountCleanupPending,
        KIBBLE_SERVICE_AUTHENTICATION_REQUIRED: .authenticationRequired,
        KIBBLE_SERVICE_UNSUPPORTED_OPERATION: .unsupportedOperation
    ]
}

extension ChatService {
    /// Read account and session facts in the same actor turn as admission.
    func admissionFacts(
        for header: ServiceRequestHeader, record: AccountRecord?, context: ServiceSessionContext
    ) -> KibbleAccountFacts {
        var facts = KibbleAccountFacts()
        facts.has_account = header.accountID != nil
        guard let record, context.allowsAccount(record.id), record.principalID == context.principalID else {
            return facts
        }
        facts.authorized = true
        facts.revision_matches = header.accountRevision == record.currentRevision
        facts.removing = record.isRemoving
        facts.enabled = record.isEnabled
        facts.changing = changing.contains(record.id)
        facts.running = runtimes[record.id] != nil
        facts.authentication = ServiceAdmission.authenticationCode(record.authenticationState)
        return facts
    }
}
