import ChatAPI
import ChatService
import Foundation
import KibbleHostFFI
import LocalBridgeBackend

/// Owns the local Rust service and serializes all access to its SQLite connections.
/// Authority comes from the existing in-process transport's trusted context.
actor NativeServiceEndpoint: ServiceAccountStateEndpoint, ServiceEventEndpoint, ServiceBinaryEndpoint {
    private var host: NativeServiceHandle?
    nonisolated let instanceID: ServiceInstanceID
    private let preferenceNamespace: String
    private var googleCredentials: [ConnectedAccountID: NativeGoogleCredentials] = [:]
    private var googleStartup: NativeGoogleStartup?
    private var linkPump: Task<Void, Never>?
    private var linkEffects: [String: Task<Void, Never>] = [:]
    private var shutdownTask: Task<Void, Never>?

    init(directory: URL, instanceID requestedInstance: ServiceInstanceID? = nil) throws {
        guard requestedInstance?.rawValue != "" else { throw ServiceFailure.invalidRequest }
        let host = try NativeServiceHandle(directory: directory, instanceID: requestedInstance)
        let instanceID = try requestedInstance ?? LocalServiceIdentity.load(in: directory)
        self.instanceID = instanceID
        preferenceNamespace = try ServiceCodec.encode(instanceID).base64EncodedString() + "."
        self.host = host
    }

    func bind(_ account: ConnectedAccountID, database: URL) throws {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let status = Data(account.rawValue.utf8).withHostBytes { account in
            Data(database.path.utf8).withHostBytes { path in
                kibble_host_bind(host.pointer, account, path)
            }
        }
        guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
    }

    func startGoogle(_ bootstrap: NativeGoogleBootstrap, cookies: any NativeGoogleCookies) throws {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let input = try ServiceCodec.encode(bootstrap)
        let status = input.withHostBytes { bytes in
            kibble_host_start_google(host.pointer, bytes, NativeGoogleCookiePort.retain(cookies))
        }
        guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
    }

    func googleStartTargets() throws -> [NativeGoogleStartTarget] {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let result = NativeServiceFrame()
        let status = result.capture { output, user in
            kibble_host_google_start_targets(host.pointer, output, user)
        }
        return try ServiceCodec.decode([NativeGoogleStartTarget].self, from: result.frame(status))
    }

    func prepareGoogleStart(_ target: NativeGoogleStartTarget) async throws {
        guard try googleStartTargets().contains(target) else { throw ServiceFailure.staleAccount }
        await closeCredentials(for: target.account)
    }

    func reportGooglePreparationAuthenticationLoss(_ target: NativeGoogleStartTarget) throws {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let status = try ServiceCodec.encode(target).withHostBytes {
            kibble_host_google_preparation_lost_authentication(host.pointer, $0)
        }
        guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
    }

    func startGoogle(for target: NativeGoogleStartTarget, credentials: NativeGoogleCredentials) throws {
        guard credentials.isActive, credentials.identity == target.selfID,
              credentials.generation == target.credentialGeneration else {
            throw ServiceFailure.authenticationRequired
        }
        guard googleCredentials[target.account] == nil else { throw ServiceFailure.operationConflict }
        let bootstrap = NativeGoogleBootstrap(
            account: target.account, revision: target.revision, accountIndex: credentials.accountIndex,
            userAgent: credentials.userAgent, apiKey: credentials.apiKey, xsrfToken: credentials.xsrfToken,
            punctualKey: credentials.punctualKey, batch: credentials.batch
        )
        try startGoogle(bootstrap, cookies: credentials)
        googleCredentials[target.account] = credentials
    }

    func stopGoogle(_ account: ConnectedAccountID) async throws {
        try Task.checkCancellation()
        await googleStartup?.cancelPreparation(for: account)
        guard let host else { throw ServiceFailure.overloaded }
        let status = host.stopGoogle(account)
        guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
        await closeCredentials(for: account)
    }

    func withHost<T>(_ operation: (OpaquePointer) throws -> T) throws -> T {
        guard let host else { throw ServiceFailure.overloaded }
        return try operation(host.pointer)
    }

    func startGoogleProviders(using prepare: @escaping NativeGooglePreparation) async throws {
        try Task.checkCancellation()
        guard host != nil, linkPump != nil, googleStartup == nil else {
            throw ServiceFailure.operationConflict
        }
        let startup = NativeGoogleStartup(endpoint: self, prepare: prepare)
        googleStartup = startup
        await startup.start()
    }

    func handle(_ request: Data, context: ServiceSessionContext) async throws -> Data {
        let pending = try beginRequest(request, body: nil, context: context)
        return try await waitForReply {
            let result = NativeServiceFrame()
            let status = result.capture { kibble_host_request_next(pending.pointer, $0, $1) }
            return status == KIBBLE_HOST_REQUEST_PENDING ? nil : try result.frame(status)
        }
    }

    func binary(_ header: Data, body: Data, context: ServiceSessionContext)
        async throws -> ServiceBinaryFrame {
        let pending = try beginRequest(header, body: body, context: context)
        return try await waitForBinaryReply(pending)
    }

    func waitForBinaryReply(_ pending: NativePendingRequest) async throws -> ServiceBinaryFrame {
        try await waitForReply {
            let result = NativeServiceFrame()
            let status = result.captureBinary { kibble_host_binary_next(pending.pointer, $0, $1) }
            return status == KIBBLE_HOST_REQUEST_PENDING ? nil : try result.binaryFrame(status)
        }
    }

    private func waitForReply<T: Sendable>(_ poll: () throws -> T?) async throws -> T {
        while true {
            try Task.checkCancellation()
            if let reply = try poll() { return reply }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    private func beginRequest(_ request: Data, body: Data?, context: ServiceSessionContext)
        throws -> NativePendingRequest {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let session = try ServiceCodec.encode(NativeServiceSession(context))
        var pointer: OpaquePointer?
        let result = NativeServiceFrame()
        let status = request.withHostBytes { request in
            session.withHostBytes { session in
                result.capture { output, user in
                    if let body {
                        return body.withHostBytes { body in
                            kibble_host_binary_start(
                                host.pointer, request, body, session, &pointer, output, user
                            )
                        }
                    }
                    return kibble_host_request_start(host.pointer, request, session, &pointer, output, user)
                }
            }
        }
        let pending = pointer.map(NativePendingRequest.init)
        guard status == KIBBLE_HOST_OK else { throw result.failure(status) }
        guard let pending else { throw ServiceFailure.invalidResponse }
        return pending
    }

    func accountSnapshot(_ request: Data, context: ServiceSessionContext) throws -> Data {
        try exchange(request, context: context, lane: UInt32(KIBBLE_HOST_ACCOUNT_SNAPSHOT))
    }

    func captureIntent(_ id: AccountLinkID, context: ServiceSessionContext) throws -> AccountLinkRecord {
        let request = try ServiceCodec.encode(ServiceRequest(
            header: .init(requestID: .init(UUID().uuidString)), payload: GetAccountLink(linkID: id)
        ))
        let data = try exchange(request, context: context, lane: UInt32(KIBBLE_HOST_LINK_CAPTURE_INTENT))
        return try ServiceCodec.decode(AccountLinkRecord.self, from: data)
    }

    func accountStates(_ request: Data, context: ServiceSessionContext) throws
        -> AsyncThrowingStream<Data, any Error> {
        let initial = try accountSnapshot(request, context: context)
        let opened = try ServiceCodec.decode(ServiceRequest.self, from: request)
        // The original deadline applies to opening the watch. Each poll
        // obtains a complete, current snapshot under the same trusted context.
        let poll = try ServiceCodec.encode(ServiceRequest(
            header: .init(requestID: opened.header.requestID, version: opened.header.version),
            payload: WatchAccounts()
        ))
        let (stream, continuation) = AsyncThrowingStream<Data, any Error>.makeStream(
            bufferingPolicy: .bufferingNewest(1)
        )
        continuation.yield(initial)
        let task = Task { [weak self] in
            do {
                var previous = initial
                while !Task.isCancelled {
                    try await Task.sleep(for: .milliseconds(200))
                    guard let self else { break }
                    let next = try await self.accountSnapshot(poll, context: context)
                    if next != previous {
                        continuation.yield(next)
                        previous = next
                    }
                }
                continuation.finish()
            } catch {
                continuation.finish(throwing: error)
            }
        }
        continuation.onTermination = { _ in task.cancel() }
        return stream
    }

    func eventPage(_ request: Data, context: ServiceSessionContext) throws -> Data {
        try exchange(request, context: context, lane: UInt32(KIBBLE_HOST_EVENT_PAGE))
    }

    func events(_ request: Data, context: ServiceSessionContext) throws
        -> AsyncThrowingStream<Data, any Error> {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let session = try ServiceCodec.encode(NativeServiceSession(context))
        var pointer: OpaquePointer?
        let result = NativeServiceFrame()
        let status = request.withHostBytes { request in
            session.withHostBytes { session in
                result.capture { output, user in
                    kibble_host_events_open(host.pointer, request, session, &pointer, output, user)
                }
            }
        }
        let handle = pointer.map(NativeEventHandle.init)
        let initial = try result.frame(status)
        guard let handle else { throw ServiceFailure.invalidResponse }
        try Task.checkCancellation()
        return NativeEventStream.open(initial: initial, source: NativeEventSource(handle))
    }

    func shutdown() async {
        if let shutdownTask {
            await shutdownTask.value
            return
        }
        let task = Task { await closeHost() }
        shutdownTask = task
        await task.value
    }

    private func closeHost() async {
        let retiredHost = host
        host = nil
        linkPump?.cancel()
        let pending = Array(linkEffects.values)
        for effect in pending { effect.cancel() }
        await googleStartup?.stop()
        googleStartup = nil
        await linkPump?.value
        for effect in pending { await effect.value }
        linkPump = nil
        for account in Array(googleCredentials.keys) {
            if let retiredHost {
                while Int(retiredHost.stopGoogle(account)) == KIBBLE_HOST_OVERLOADED {
                    try? await Task.sleep(for: .milliseconds(5))
                }
            }
            await closeCredentials(for: account)
        }
        withExtendedLifetime(retiredHost) {}
    }

    private func closeCredentials(for account: ConnectedAccountID) async {
        guard let credentials = googleCredentials[account] else { return }
        await credentials.close()
        if googleCredentials[account] === credentials {
            googleCredentials[account] = nil
        }
    }

    private func exchange(_ request: Data, context: ServiceSessionContext, lane: UInt32) throws -> Data {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        let session = try ServiceCodec.encode(NativeServiceSession(context))
        let result = NativeServiceFrame()
        let status = request.withHostBytes { request in
            session.withHostBytes { session in
                result.capture { output, user in
                    kibble_host_exchange(host.pointer, lane, request, session, output, user)
                }
            }
        }
        try Task.checkCancellation()
        return try result.frame(status)
    }
}

extension NativeServiceEndpoint {
    func enableAccountCustody(
        _ custody: any AccountLinkCustody, forgetPreferences: NativePreferenceCleanup? = nil
    ) throws {
        try Task.checkCancellation()
        guard let host else { throw ServiceFailure.overloaded }
        guard linkPump == nil else { throw ServiceFailure.operationConflict }
        let status = kibble_host_enable_account_custody(host.pointer)
        guard status == KIBBLE_HOST_OK else { throw hostFailure(status) }
        let namespace = preferenceNamespace
        let forget = forgetPreferences ?? { identity in
            NativeAccountPolicies.forgetPreferences(
                namespace: namespace, identity: identity, preferenceSuite: nil
            )
        }
        let port = NativeAccountCustody(vault: custody, forgetPreferences: forget)
        linkPump = Task { [weak self] in
            while !Task.isCancelled {
                guard let dispatched = await self?.dispatchCustodyWork(using: port) else { return }
                if !dispatched { try? await Task.sleep(for: .milliseconds(25)) }
            }
        }
    }

    private func dispatchCustodyWork(using custody: NativeAccountCustody) -> Bool {
        guard let host else { return false }
        let result = NativeServiceFrame()
        let status = result.capture { output, user in
            kibble_host_next_custody_work(host.pointer, output, user)
        }
        guard let frame = try? result.frame(status),
              let work = try? ServiceCodec.decode(NativeCustodyWork?.self, from: frame) else { return false }
        linkEffects[work.ticket] = Task { [weak self] in
            let report = await work.complete(using: custody) { [weak self] account in
                guard let self else { throw ServiceFailure.overloaded }
                try await self.stopGoogle(account)
            }
            await self?.reportCustodyWork(report)
        }
        return true
    }

    private func reportCustodyWork(_ report: NativeCustodyReport) async {
        defer { linkEffects[report.ticket] = nil }
        guard let frame = try? ServiceCodec.encode(report) else { return }
        while !Task.isCancelled, let host {
            let status = frame.withHostBytes { kibble_host_report_custody_work(host.pointer, $0) }
            guard Int(status) == KIBBLE_HOST_OVERLOADED else { return }
            try? await Task.sleep(for: .milliseconds(5))
        }
    }
}

final class NativePendingRequest {
    let pointer: OpaquePointer

    init(_ pointer: OpaquePointer) {
        self.pointer = pointer
    }

    deinit {
        kibble_host_request_close(pointer)
    }
}

private struct NativeServiceSession: Encodable {
    let principal: String
    let device: String
    let session: String
    let grants: [String]
    let allAccounts: Bool
    let canLink: Bool

    init(_ context: ServiceSessionContext) {
        principal = context.principalID.rawValue
        device = context.deviceID.rawValue
        session = context.sessionID.rawValue
        grants = context.accounts.map(\.rawValue)
        allAccounts = context.hasAllAccountAccess
        canLink = context.canLinkAccounts
    }
}
