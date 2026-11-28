import ChatAPI
import ChatKit
import Foundation

/// Account runtimes belong to this host, independently of client subscriptions.
public actor ChatService: ServiceEventEndpoint, ServiceAccountStateEndpoint {
    let registry: any AccountRegistry
    let storage: any ServiceStorageFactory
    let providers: any AccountProviderFactory
    let transferFiles: (any ServiceTransferStorageFactory)?
    let transferLimits: ServiceTransferLimits
    let transferNow: @Sendable () -> Date
    let notificationHost: (any ServiceNotificationHost)?
    let callReservations = CallDeviceReservations()
    let providerStarts: AccountWorkAdmission
    let providerStops: AccountWorkAdmission
    let providerWork: AccountWorkAdmission
    let callCleanupAdmission: AccountWorkAdmission
    var records: [ConnectedAccountID: AccountRecord] = [:]
    var runtimes: [ConnectedAccountID: AccountRuntime] = [:]
    var changing: Set<ConnectedAccountID> = []
    var deferredFaults: [ConnectedAccountID: RuntimeIncident] = [:]
    var maintenance: [ConnectedAccountID: Task<Void, Never>] = [:]
    let linkCustody: (any AccountLinkCustody)?
    var links: [AccountLinkID: AccountLinkRecord] = [:]
    var linkTasks: [AccountLinkID: Task<AccountLinkSummary, any Error>] = [:]
    let policies: any AccountPolicyStore
    let instanceID: ServiceInstanceID
    var policyRevisions: [ConnectedAccountID: String] = [:]
    private let ownership: (any ServiceOwnership)?
    private var lease: (any ServiceOwnershipLease)?
    private var drained: [CheckedContinuation<Void, Never>] = []
    let accountWatchers: AccountWatchers
    var accountWatchCount: Int { accountWatchers.count }
    var runtimeStatuses: [ConnectedAccountID: RuntimeStatusEntry] = [:]
    private var restored = false
    var restoredForSubscriptions: Bool {
        restored
    }

    var shuttingDown = false
    private var shutdownFinished = false
    private var shutdownWaiters: [CheckedContinuation<Void, Never>] = []

    public init(
        registry: any AccountRegistry,
        storage: any ServiceStorageFactory,
        providers: any AccountProviderFactory,
        transferFiles: (any ServiceTransferStorageFactory)? = nil,
        transferLimits: ServiceTransferLimits = ServiceTransferLimits(),
        transferNow: @escaping @Sendable () -> Date = { Date() },
        linkCustody: (any AccountLinkCustody)? = nil,
        ownership: (any ServiceOwnership)? = nil,
        policies: (any AccountPolicyStore)? = nil,
        notificationHost: (any ServiceNotificationHost)? = nil,
        maximumAccountSubscriptions: Int = 128,
        maximumConcurrentProviderStarts: Int = 4, maximumConcurrentProviderStops: Int = 8,
        maximumConcurrentCallStops: Int = 8,
        maximumConcurrentProviderWork: Int = 16, maximumProviderWorkPerAccount: Int = 4,
        instanceID: ServiceInstanceID = ServiceInstanceID(UUID().uuidString)
    ) {
        callCleanupAdmission = AccountWorkAdmission(limit: maximumConcurrentCallStops)
        providerWork = AccountWorkAdmission(
            limit: maximumConcurrentProviderWork, perOwnerLimit: maximumProviderWorkPerAccount,
            interactiveReserve: 1
        )
        providerStarts = AccountWorkAdmission(limit: maximumConcurrentProviderStarts)
        providerStops = AccountWorkAdmission(limit: maximumConcurrentProviderStops)
        accountWatchers = AccountWatchers(limit: maximumAccountSubscriptions)
        self.instanceID = instanceID
        self.registry = registry
        self.storage = storage
        self.providers = providers
        self.transferFiles = transferFiles
        self.transferLimits = transferLimits
        self.transferNow = transferNow
        self.notificationHost = notificationHost
        self.linkCustody = linkCustody
        self.ownership = ownership
        self.policies = policies ?? (registry as? any AccountPolicyStore) ?? UnavailableAccountPolicyStore()
    }

    public func restore() async throws {
        guard !shuttingDown else { throw ServiceFailure.overloaded }
        guard !restored else { return }
        let acquired = try ownership?.acquire()
        let accounts: [AccountRecord]
        do {
            accounts = try registry.accounts()
            if let linkRegistry = registry as? any AccountLinkRegistry {
                _ = try (registry as? any AccountLinkHistoryStore)?.pruneLinkHistory()
                links = try Dictionary(uniqueKeysWithValues: linkRegistry.links().map { ($0.id, $0) })
            }
        } catch {
            acquired?.release()
            throw error
        }
        lease = acquired
        records = Dictionary(uniqueKeysWithValues: accounts.map { ($0.id, $0) })
        assignMissingPositions()
        restored = true
        for record in accounts where AccountRecovery.restore(record) == .start {
            guard !shuttingDown else { return }
            // A damaged account cache must not prevent healthy accounts from
            // starting. Its next explicit enable request can retry the open.
            if let runtime = try? makeRuntime(record) {
                runtimes[record.id] = runtime
                await runtime.start()
            }
        }
        guard !shuttingDown else { return }
        for record in accounts where AccountRecovery.restore(record) == .remove {
            maintenance[record.id] = Task { await resumeRemoval(record) }
        }
        restoreAuthenticationRecovery()
        restoreLinks()
    }

    private func resumeRemoval(_ record: AccountRecord) async {
        try? await remove(record)
        maintenance[record.id] = nil
    }

    public func handle(_ bytes: Data, context: ServiceSessionContext) async throws -> Data {
        guard bytes.count <= 4 * 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
        let request = try ServiceRequestDecoding.decode(bytes)
        let result: ServiceResult
        do {
            try ServiceAdmission.checkVersion(request.header.version)
            try ServiceAdmission.checkAvailability(
                ready: restored && !shuttingDown,
                deadline: request.header.deadline
            )
            result = try await .success(route(request, context: context))
        } catch {
            result = .failure(serviceFailure(error))
        }
        return try ServiceReplyEncoding.encode(replyingTo: request, result: result)
    }

    public func events(
        _ bytes: Data,
        context: ServiceSessionContext
    ) async throws -> AsyncThrowingStream<Data, any Error> {
        guard bytes.count <= 4 * 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
        let request = try ServiceRequestDecoding.decode(bytes)
        try ServiceAdmission.checkVersion(request.header.version)
        try ServiceAdmission.checkAvailability(ready: true, deadline: request.header.deadline)
        let payload = try request.decodePayload(ReadEvents.self)
        let record = request.header.accountID.flatMap { records[$0] }
        try ServiceAdmission.stream(
            ready: restored && !shuttingDown,
            facts: admissionFacts(for: request.header, record: record, context: context)
        )
        guard let record, let runtime = runtimes[record.id] else { throw ServiceFailure.internalFailure }
        return try await runtime.subscribe(
            after: payload.cursor, attachment: payload.clientAttachmentID, context: context
        )
    }

    private func route(_ request: ServiceRequest, context: ServiceSessionContext) async throws -> JSONValue {
        let record = request.header.accountID.flatMap { records[$0] }
        let route = try ServiceAdmission.control(
            request.operation,
            facts: admissionFacts(for: request.header, record: record, context: context)
        )
        switch route {
        case .metadata:
            return try await metadata(request, context: context)
        case .listAccounts:
            _ = try request.decodePayload(ListAccounts.self)
            return try await listAccounts(context)
        case .reorderAccounts:
            let payload = try request.decodePayload(ReorderAccounts.self)
            return try ServiceCodec.value(reorderAccounts(payload.accounts, context: context))
        case .listAccountLinks:
            _ = try request.decodePayload(ListAccountLinks.self)
            guard context.canLinkAccounts else { throw ServiceFailure.notAuthorized }
            return try ServiceCodec.value(pendingLinks(context))
        case .accountLink:
            return try await routeLink(request, context: context)
        case let .account(operation):
            guard let record else { throw ServiceFailure.internalFailure }
            return try await routeAccount(
                operation, request: request, record: record, runtime: runtimes[record.id], context: context
            )
        }
    }

    private func routeAccount(
        _ operation: ServiceAdmission.AccountRoute, request: ServiceRequest, record: AccountRecord,
        runtime: AccountRuntime?, context: ServiceSessionContext
    ) async throws -> JSONValue {
        switch operation {
        case .retryRecovery:
            _ = try request.decodePayload(RetryAccountRecovery.self)
            return try await ServiceCodec.value(retryAuthenticationRecovery(record))
        case .setEnabled:
            let payload = try request.decodePayload(SetAccountEnabled.self)
            return try await ServiceCodec.value(setEnabled(payload.enabled, record: record))
        case .remove:
            let payload = try request.decodePayload(RemoveAccount.self)
            try await remove(record, forgettingSettings: payload.forgetsSettings)
            return try ServiceCodec.value(ServiceUnit())
        case .signOut:
            _ = try request.decodePayload(SignOutAccount.self)
            return try await ServiceCodec.value(signOut(record))
        case .policy:
            return try await accountPolicy(request, record: record)
        case .getOperation:
            if let runtime {
                return try await runtime.handle(request)
            }
            return try readDisabledAccount(request, account: record.id)
        case .runtime:
            guard let runtime else { throw ServiceFailure.internalFailure }
            return try await runtime.handle(request, context: context)
        }
    }

    private func setEnabled(_ enabled: Bool, record: AccountRecord) async throws -> AccountSummary {
        guard record.authenticationState != "erasing" else { throw ServiceFailure.accountCleanupPending }
        guard !changing.contains(record.id) else { throw ServiceFailure.overloaded }
        changing.insert(record.id)
        defer { finishChange(record.id) }
        var record = record
        record.isEnabled = enabled
        try registry.save(record)
        records[record.id] = record
        accountStateChanged()
        if !enabled {
            if let runtime = runtimes[record.id] {
                await runtime.stop()
                runtimes[record.id] = nil
            }
        } else if runtimes[record.id] == nil, record.authenticationState == nil {
            let runtime = try makeRuntime(record)
            runtimes[record.id] = runtime
            await runtime.start()
        }
        return accountSummary(record)
    }

    public func shutdown() async {
        if shuttingDown {
            if !shutdownFinished {
                await withCheckedContinuation { shutdownWaiters.append($0) }
            }
            return
        }
        shuttingDown = true
        accountWatchers.finishAll()
        let linking = Array(linkTasks.values)
        for task in linking {
            task.cancel()
        }
        for task in linking {
            _ = await task.result
        }
        let cleanup = Array(maintenance.values)
        for task in cleanup {
            task.cancel()
        }
        for task in cleanup {
            await task.value
        }
        let all = Array(runtimes.values)
        await withTaskGroup(of: Void.self) { group in
            for runtime in all {
                group.addTask { await runtime.stop() }
            }
        }
        runtimes.removeAll()
        runtimeStatuses.removeAll()
        await awaitChanges()
        lease?.release()
        lease = nil
        shutdownFinished = true
        let waiters = shutdownWaiters
        shutdownWaiters = []
        waiters.forEach { $0.resume() }
    }
}

extension ChatService {
    /// A removal resumed after an interruption keeps the original choice to
    /// forget settings: it is part of the persisted intent.
    private func remove(_ record: AccountRecord, forgettingSettings: Bool = false) async throws {
        guard !changing.contains(record.id) else { throw ServiceFailure.overloaded }
        changing.insert(record.id)
        defer { finishChange(record.id) }
        var removing = record
        removing.isEnabled = false
        removing.isRemoving = true
        if forgettingSettings {
            removing.forgetsSettings = true
        }
        try await runCleanup(.removal(forgetSettings: removing.forgetsSettings == true), record: removing)
    }

    func finishChange(_ id: ConnectedAccountID) {
        changing.remove(id)
        if runtimes[id] == nil {
            runtimeStatuses[id] = nil
        }
        accountStateChanged()
        if let incident = deferredFaults.removeValue(forKey: id) {
            runtimeFailed(
                id,
                generation: incident.generation,
                instanceID: incident.instanceID,
                fault: incident.fault
            )
        }
        guard changing.isEmpty else { return }
        let waiting = drained
        drained.removeAll()
        for continuation in waiting {
            continuation.resume()
        }
    }

    private func awaitChanges() async {
        guard !changing.isEmpty else { return }
        await withCheckedContinuation { drained.append($0) }
    }

    public var activeRuntimeCount: Int {
        runtimes.count
    }
}
