import ChatAPI
import ChatKit
import ChatRules
import Foundation

enum RuntimeFault: Sendable { case authentication, storage }

struct RuntimeIncident: Sendable {
    let generation: String
    let instanceID: UUID
    let fault: RuntimeFault
}

actor AccountRuntime {
    nonisolated let instanceID: UUID
    private let onStatus: @Sendable (RuntimeStatus) async -> Void
    private let onFault: @Sendable (RuntimeFault) async -> Void
    let onProfile: @Sendable (AccountProfile) async -> Void
    private var lifecycle: RuntimeLifecycle
    private var stopWaiters: [CheckedContinuation<Void, Never>] = []
    let record: AccountRecord
    let storage: any ServiceAccountStorage
    let policies: any AccountPolicyStore
    let factory: any AccountProviderFactory
    let providerStarts: AccountWorkAdmission
    let providerStops: AccountWorkAdmission
    let providerWork: AccountWorkAdmission
    let callCleanupAdmission: AccountWorkAdmission

    let subscriptions = ServiceSubscriptions()
    var hasSubscribers: Bool { !subscriptions.isEmpty }
    var clientInterests: [ClientInterestKey: ClientInterestSlot] = [:]
    var interestSweep: Task<Void, Never>?
    var interestPublisher: Task<Void, Never>?
    var interestFault: Task<Void, Never>?
    var interestRevision: UInt64 = 0
    var publishedInterestRevision: UInt64 = 0
    var interestDirty = false
    var forceInterestPublish = false
    var publishedInterests = ClientInterestAggregate()
    var interestWaiters: [UUID: ClientInterestWaiter] = [:]
    var typingRefreshRequested: Set<ClientTypingTarget> = []
    var typingStartInFlight = false
    var checkpointedBackend: (any ProviderCheckpointBackend)?
    var backend: (any ChatBackend)?
    var now: @Sendable () -> Date = { Date() }
    var mediaFactsVersion = UUID()
    /// Provider changes, distinct from references issued by concurrent queries.
    var managementQueries: [UUID: PendingManagementRead] = [:]
    var pinQueries: [UUID: PendingPinRead] = [:]
    var resourceSync: [ResourceSyncAddress: ResourceSyncStatus] = [:]
    var reads = AccountReadState()
    var worldVersion = UUID()
    var historyWorldVersion = UUID()
    var historyVersions: [Conversation.ID: UUID] = [:]
    var worldRefresh: Task<Void, Never>?
    var worldRefreshRequested = false
    var historyRefresh = HistoryRefreshLanes()
    var backfill: Task<Void, Never>?
    var backfillRequested = false
    var backfillReplayRequested = false
    var backfillHeads: [Conversation.ID: MentionBackfillHead] = [:]
    var profileRefresh: Task<Void, Never>?
    var pendingSelf: Member?
    var startup: Task<Void, Never>?
    private var consumer: Task<Void, Never>?
    var requests: [UUID: Task<JSONValue, any Error>] = [:]
    var binaryRequests: [UUID: Task<ServiceBinaryFrame, any Error>] = [:]
    var transferStorage: (any ServiceTransferStorage)?
    let transferLimits: ServiceTransferLimits
    let transferNow: @Sendable () -> Date
    let notificationHost: (any ServiceNotificationHost)?
    let notificationService: ServiceInstanceID
    var notificationJob: Task<Void, Never>?
    var notificationDirty = false
    let callReservations: CallDeviceReservations
    var calls: [ServiceDeviceID: ServiceCallRuntime] = [:]
    var callDirectoryRefresh: Task<Void, Never>?
    var callDirectoryDirty = false
    var callStops: [Task<Void, Never>] = []
    var callWorldVersion = UUID()
    var callFactsVersions: [Conversation.ID: UUID] = [:]
    var uploads: [ServiceTransferID: UploadSlot] = [:]
    var downloads: [ServiceTransferID: DownloadSlot] = [:]
    var uploadExpiry: Task<Void, Never>?
    private(set) var connection: ConnectionState = .idle
    private(set) var capabilities = Capabilities()

    init(
        record: AccountRecord,
        storage: any ServiceAccountStorage,
        factory: any AccountProviderFactory,
        policies: any AccountPolicyStore,
        instanceID: UUID,
        notificationHost: (any ServiceNotificationHost)? = nil,
        notificationService: ServiceInstanceID = ServiceInstanceID("embedded"),
        callReservations: CallDeviceReservations = CallDeviceReservations(),
        providerStarts: AccountWorkAdmission = AccountWorkAdmission(limit: 4),
        providerStops: AccountWorkAdmission = AccountWorkAdmission(limit: 8),
        providerWork: AccountWorkAdmission = AccountWorkAdmission(
            limit: 16, perOwnerLimit: 4, interactiveReserve: 1
        ),
        callCleanupAdmission: AccountWorkAdmission = AccountWorkAdmission(limit: 8),
        transferStorage: (any ServiceTransferStorage)? = nil,
        transferLimits: ServiceTransferLimits = ServiceTransferLimits(),
        transferNow: @escaping @Sendable () -> Date = { Date() },
        onStatus: @escaping @Sendable (RuntimeStatus) async -> Void,
        onProfile: @escaping @Sendable (AccountProfile) async -> Void = { _ in },
        onFault: @escaping @Sendable (RuntimeFault) async -> Void
    ) {
        self.instanceID = instanceID
        lifecycle = RuntimeLifecycle(owner: instanceID)
        self.notificationHost = notificationHost
        self.notificationService = notificationService
        self.callReservations = callReservations
        self.callCleanupAdmission = callCleanupAdmission
        self.providerWork = providerWork
        self.providerStarts = providerStarts; self.providerStops = providerStops
        self.transferStorage = transferStorage
        self.transferLimits = transferLimits
        self.transferNow = transferNow
        self.onStatus = onStatus
        self.onProfile = onProfile
        self.onFault = onFault
        self.record = record
        self.storage = storage
        self.factory = factory
        self.policies = policies
    }

    func install(_ provider: AccountProvider, epoch: RuntimeEpoch) async -> Bool {
        guard isCurrent(epoch) else { return false }
        let backend = provider.backend
        now = provider.now
        self.backend = backend
        if interestDirty {
            clientInterestsChanged()
        }
        capabilities = installedCapabilities(from: backend)
        if let source = backend as? any ProviderCheckpointBackend, await source.usesProviderCheckpoints() {
            guard isCurrent(epoch) else { return false }
            guard storage is any ServiceProviderCheckpointStorage else {
                await quarantine(.storage)
                return false
            }
            checkpointedBackend = source
            consumer = Task { [weak self] in await self?.consumeProviderBatches(from: source, epoch: epoch) }
        } else {
            guard isCurrent(epoch) else { return false }
            let events = backend.events
            consumer = Task { [weak self] in
                for await event in events {
                    guard !Task.isCancelled else { return }
                    await self?.ingest(event, epoch: epoch)
                }
            }
        }
        await installCalls(provider.calls)
        await publishStatus()
        notificationsChanged()
        return isCurrent(epoch)
    }

    @discardableResult
    func appendAndPublish(_ event: ChatEvent, live: Bool) throws -> ServiceCursor {
        invalidateCallFacts(for: event)
        let cursor = try storage.append(event, live: live)
        callDirectoryChanged(by: event)
        if ServiceReducer.hasEffects(for: event) {
            notificationsChanged()
        }
        invalidateMediaQueries(for: event)
        try publish(ServiceEventPage(
            checkpoint: cursor,
            snapshot: nil,
            events: [ServiceEvent(cursor: cursor, event: event, isLiveArrival: live)],
            hasMore: false
        ))
        if case let .resourceSyncChanged(status) = event {
            resourceSyncCommitted(status)
        }
        if case let .connectionStateChanged(state) = event {
            connection = state
        }
        return cursor
    }

    func quarantine(_ fault: RuntimeFault) async {
        guard lifecycle.beginQuarantine() else { return }
        connection = .disconnected(reason: nil, issue: nil)
        consumer?.cancel()
        notificationJob?.cancel()
        _ = stopCalls()
        for request in requests.values {
            request.cancel()
        }
        _ = cancelClientInterestJobs()
        for task in reads.workers {
            task.cancel()
        }
        _ = cancelUploadJobs()
        for request in binaryRequests.values {
            request.cancel()
        }
        subscriptions.finishAll(error: .accountCleanupPending)
        // The callback records/schedules recovery and returns without awaiting
        // teardown, which must be able to drain this consumer/startup task.
        await onFault(fault)
    }

    func stop() async {
        switch lifecycle.beginStop() {
        case .finished: return
        case .wait:
            await withCheckedContinuation { stopWaiters.append($0) }
            return
        case .begin: break
        }
        subscriptions.finishAll(error: .accountDisabled)
        startup?.cancel()
        consumer?.cancel()
        let effects = [worldRefresh, backfill, notificationJob, profileRefresh, callDirectoryRefresh]
            .compactMap(\.self) + historyRefresh.workers + cancelClientInterestJobs() + reads.workers
        for task in effects {
            task.cancel()
        }
        let callCleanup = stopCalls()
        let pending = Array(requests.values)
        let binaries = Array(binaryRequests.values)
        let expiry = cancelUploadJobs()
        for request in binaries {
            request.cancel()
        }
        for request in pending {
            request.cancel()
        }
        await drainRequests(pending, binaries: binaries, expiry: expiry, effects: effects + callCleanup)
        await withdrawHostNotifications()
        notificationJob = nil
        calls = [:]; callStops = []; callDirectoryRefresh = nil; callDirectoryDirty = false
        worldRefresh = nil; historyRefresh = HistoryRefreshLanes(); backfill = nil; profileRefresh = nil
        pendingSelf = nil; backfillHeads.removeAll(); historyVersions.removeAll()
        clientInterests.removeAll()
        interestSweep = nil; interestPublisher = nil; interestFault = nil; typingRefreshRequested.removeAll()
        reads = AccountReadState()
        checkpointedBackend = nil
        backend = nil
        startup = nil
        consumer = nil
        connection = .disconnected(reason: nil, issue: nil)
        _ = try? storage.append(.connectionStateChanged(.disconnected(reason: nil, issue: nil)), live: false)
        lifecycle.didDrain()
        let waiting = stopWaiters
        stopWaiters.removeAll()
        for waiter in waiting {
            waiter.resume()
        }
    }
}

extension AccountRuntime {
    func ingest(_ event: ChatEvent, epoch: RuntimeEpoch) async {
        guard lifecycle.accepts(epoch) else { return }
        guard RuntimeLifecycle.acceptsProviderEvent(event, accountMember: record.selfID) else {
            await quarantine(.authentication)
            return
        }
        do {
            invalidateQueries(for: event)
            try appendAndPublish(event, live: true)
            await scheduleEffects(for: event)
            if case .connectionStateChanged = event {
                await publishStatus()
            }
        } catch {
            await quarantine(.storage)
        }
    }

    private func drainRequests(
        _ pending: [Task<JSONValue, any Error>], binaries: [Task<ServiceBinaryFrame, any Error>],
        expiry: Task<Void, Never>?, effects: [Task<Void, Never>]
    ) async {
        if let backend {
            await providerStops.cleanup { await backend.disconnect() }
        }
        for request in pending {
            _ = await request.result
        }
        for request in binaries {
            _ = await request.result
        }
        await expiry?.value
        await closeUploadStorage()
        await startup?.value
        await consumer?.value
        for task in effects {
            await task.value
        }
    }

    var quarantinedForSubscription: Bool {
        lifecycle.quarantined
    }

    var stopped: Bool {
        lifecycle.stopped
    }

    var currentEpoch: RuntimeEpoch {
        lifecycle.epoch
    }

    func beginStartup() -> RuntimeEpoch? {
        lifecycle.beginStartup()
    }

    func requireRuntimeAccess(_ epoch: RuntimeEpoch? = nil, transport: Bool = false) throws {
        try lifecycle.requireAccess(epoch ?? currentEpoch, transport: transport)
    }

    func publishProviderStatus() async {
        await publishStatus()
    }

    func setProviderConnection(_ value: ConnectionState) {
        connection = value
    }

    private func publishStatus() async {
        await onStatus(RuntimeStatus(connection: connection, capabilities: capabilities))
    }

    func isCurrent(_ epoch: RuntimeEpoch) -> Bool {
        acceptsRuntimeEpoch(epoch) && !Task.isCancelled
    }

    func acceptsRuntimeEpoch(_ epoch: RuntimeEpoch) -> Bool {
        lifecycle.accepts(epoch)
    }
}
