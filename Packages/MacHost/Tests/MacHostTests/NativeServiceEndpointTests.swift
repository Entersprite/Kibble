import ChatAPI
import ChatServiceStorage
import Foundation
import InProcessChatTransport
@testable import MacHost
import ServiceClient
import Synchronization
import Testing

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct NativeServiceEndpointTests {
    @Test func rustInitializesAnEmptyRegistryAndRestoresPendingSignIn() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("empty-fixture"))
        let context = ServiceSessionContext(
            principalID: .init("owner"), deviceID: .init("device"), sessionID: .init("session"),
            accounts: [], hasAllAccountAccess: true, canLinkAccounts: true
        )
        let native = client(endpoint, context)
        #expect(try await native.serviceInfo().instanceID.rawValue == "empty-fixture")
        #expect(try await native.accounts().isEmpty)
        #expect(try await endpoint.googleStartTargets().isEmpty)
        let operation = ServiceOperationID("fixture-link")
        let link = try await native.beginLink(operationID: operation)
        #expect(link.phase == "pendingCapture")
        #expect(try await native.beginLink(operationID: operation) == link)
        try await verifyLinkScope(endpoint, link: link, operation: operation, context: context)
        await endpoint.shutdown()
        let registry = directory.appendingPathComponent("registry.sqlite")
        #expect(FileManager.default.fileExists(atPath: registry.path))
        let swiftRegistry = try SQLiteAccountRegistry(path: registry.path)
        #expect(try swiftRegistry.links().map(\.summary) == [link])
        try swiftRegistry.close()

        let reopened = try NativeServiceEndpoint(directory: directory, instanceID: .init("empty-fixture"))
        let restored = client(reopened, context)
        #expect(try await restored.link(link.id) == link)
        #expect(try await restored.pendingLinks() == [link])
        #expect(try await restored.beginLink(operationID: operation) == link)
        #expect(try await restored.accounts().isEmpty)
        await reopened.shutdown()
    }

    private func verifyLinkScope(
        _ endpoint: NativeServiceEndpoint, link: AccountLinkSummary,
        operation: ServiceOperationID, context: ServiceSessionContext
    ) async throws {
        let intent = try await endpoint.captureIntent(link.id, context: context)
        #expect(intent.id == link.id)
        #expect(intent.operationID == operation)
        #expect(intent.accountID == link.accountID)
        #expect(intent.principalID == context.principalID && intent.deviceID == context.deviceID)
        #expect(intent.expiresAt > Date())
        let foreignDevice = ServiceSessionContext(
            principalID: context.principalID, deviceID: .init("other"), sessionID: .init("other"),
            accounts: [], hasAllAccountAccess: true, canLinkAccounts: true
        )
        let foreign = client(endpoint, foreignDevice)
        #expect(try await foreign.pendingLinks().isEmpty)
        await #expect(throws: ServiceFailure.notAuthorized) { try await foreign.link(link.id) }
        await #expect(throws: ServiceFailure.notAuthorized) {
            try await endpoint.captureIntent(link.id, context: foreignDevice)
        }
    }

    @Test func swiftClientCanHandAnExistingInstallationToRustAndBack() async throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let fixture = SystemAccountFixtureHost(directory: directory)
        await fixture.start()
        let originalService = try #require(fixture.service)
        let context = try #require(fixture.context)
        let original = client(originalService, context)
        let instance = try await original.serviceInfo().instanceID
        let originalAccounts = try await original.accounts()
        let personal = try #require(originalAccounts.first { $0.id.rawValue == "personal" })
        let revision = try #require(personal.revision)
        let checkpoint = try await original.call(GetProjectionCheckpoint(), account: personal.id)
        #expect(throws: ServiceFailure.ownerBusy) {
            try NativeServiceEndpoint(directory: directory, instanceID: instance)
        }
        await fixture.stop()

        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: instance)
        let accountDirectory = Data(personal.id.rawValue.utf8).base64EncodedString()
        let database = directory.appendingPathComponent("service").appendingPathComponent(accountDirectory)
            .appendingPathComponent("service.sqlite")
        try await endpoint.bind(personal.id, database: database)
        let rustClient = client(endpoint, context)
        #expect(try await rustClient.serviceInfo().instanceID == instance)
        #expect(try await rustClient.accounts().map(\.id) == originalAccounts.map(\.id))
        let persisted = try await rustClient.call(GetProjectionCheckpoint(), account: personal.id)
        #expect(persisted.streamID == checkpoint.streamID)
        #expect(persisted.sequence >= checkpoint.sequence)
        try await verifyPages(
            endpoint, context, account: personal.id, revision: revision, checkpoint: persisted
        )
        try await verifyEventsRefuseInactiveCache(endpoint, context, account: personal.id, revision: revision)
        try await verifyBinaryRefusesInactiveCache(
            endpoint, context, account: personal.id, revision: revision
        )
        try await verifyCommandRefusesInactiveCache(rustClient, account: personal.id, revision: revision)
        try await verifyCookiePort(endpoint, account: personal.id, revision: revision)
        let order = try await verifyAccountLifecycle(endpoint, context, originalAccounts, personal: personal)

        let saved = try await verifyWatchReceivesPolicyChange(rustClient, account: personal.id)
        await fixture.start()
        #expect(fixture.workspace == nil)
        await endpoint.shutdown()
        await #expect(throws: ServiceFailure.overloaded) { try await rustClient.serviceInfo() }
        await fixture.start()
        let restored = try #require(fixture.service)
        try await verifyRestoredState(
            client(restored, context), order: order, disabled: personal.id, policy: saved
        )
        await fixture.stop()
    }

    private func verifyRestoredState(
        _ client: AccountClient, order: [ConnectedAccountID],
        disabled: ConnectedAccountID, policy: AccountPolicy
    ) async throws {
        let restoredPolicy = try await client.call(GetDefaultPolicy())
        #expect(restoredPolicy.revision == policy.revision)
        #expect(restoredPolicy.settings.resolvedGlobal.sound == .system)
        let restoredAccounts = try await client.accounts()
        #expect(restoredAccounts.map(\.id) == order)
        #expect(restoredAccounts.first { $0.id == disabled }?.isEnabled == false)
    }

    private func verifyAccountLifecycle(
        _ endpoint: NativeServiceEndpoint, _ context: ServiceSessionContext, _ accounts: [AccountSummary],
        personal: AccountSummary
    ) async throws -> [ConnectedAccountID] {
        let target = try #require(try await endpoint.googleStartTargets().first { $0.account == personal.id })
        #expect(target.selfID == personal.selfID)
        #expect(target.revision == personal.revision)

        let managed = client(endpoint, ServiceSessionContext(
            principalID: context.principalID, deviceID: context.deviceID, sessionID: context.sessionID,
            accounts: [], hasAllAccountAccess: true, canLinkAccounts: true
        ))
        let first = try #require(accounts.last?.id)
        await #expect(throws: ServiceFailure.notAuthorized) {
            try await client(endpoint, context).reorder([first])
        }
        await #expect(throws: ServiceFailure.invalidRequest) { try await managed.reorder([first, first]) }
        await #expect(throws: ServiceFailure.accountNotFound) {
            try await managed.reorder([.init("foreign")])
        }
        let order = try await managed.reorder([first]).map(\.id)
        #expect(order == [first] + accounts.map(\.id).filter { $0 != first })

        let disabled = try await managed.setEnabled(false, account: personal.id)
        #expect(disabled.isEnabled == false)
        #expect(disabled.revision == personal.revision)
        #expect(try await endpoint.googleStartTargets().contains(target) == false)
        await #expect(throws: ServiceFailure.staleAccount) { try await endpoint.prepareGoogleStart(target) }
        return order
    }

    private func verifyPages(
        _ endpoint: NativeServiceEndpoint, _ context: ServiceSessionContext, account: ConnectedAccountID,
        revision: ServiceAccountRevision, checkpoint: ServiceCursor
    ) async throws {
        let watch = try ServiceCodec.encode(ServiceRequest(
            header: .init(requestID: .init("snapshot")), payload: WatchAccounts()
        ))
        let eventRequest = try ServiceCodec.encode(ServiceRequest(
            header: .init(requestID: .init("events"), accountID: account, accountRevision: revision),
            payload: ReadEvents(cursor: checkpoint, limit: 1)
        ))
        let snapshotBytes = try await endpoint.accountSnapshot(watch, context: context)
        let snapshot = try ServiceCodec.decode(AccountStateSnapshot.self, from: snapshotBytes)
        #expect(snapshot.accounts.map(\.id) == (try await client(endpoint, context).accounts()).map(\.id))
        let pageBytes = try await endpoint.eventPage(eventRequest, context: context)
        let page = try ServiceCodec.decode(ServiceEventPage.self, from: pageBytes)
        #expect(page.checkpoint.accountID == account)
        #expect(page.checkpoint.streamID == checkpoint.streamID)
        #expect(page.events.allSatisfy { !$0.isLiveArrival })

        let denied = ServiceSessionContext(
            principalID: context.principalID, deviceID: context.deviceID,
            sessionID: .init("ungranted-client"), accounts: []
        )
        await #expect(throws: ServiceFailure.notAuthorized) {
            try await endpoint.eventPage(eventRequest, context: denied)
        }
        let forgedData = try ServiceCodec.encode(ServiceRequest(
            header: .init(requestID: .init("forged"), accountID: account, accountRevision: revision),
            operation: GetProjectionCheckpoint.operation,
            payload: .object(["allAccounts": .bool(true), "grants": .array([.string(account.rawValue)])])
        ))
        let forgedReply = try await endpoint.handle(forgedData, context: denied)
        let forgedResult = try ServiceCodec.decode(ServiceResponse.self, from: forgedReply)
        #expect(throws: ServiceFailure.notAuthorized) {
            try forgedResult.value(for: GetProjectionCheckpoint.self)
        }
    }

    private func client(_ endpoint: any ServiceEndpoint, _ context: ServiceSessionContext) -> AccountClient {
        AccountClient(transport: InProcessChatTransport(endpoint: endpoint, context: context))
    }

    private func verifyEventsRefuseInactiveCache(
        _ endpoint: NativeServiceEndpoint, _ context: ServiceSessionContext,
        account: ConnectedAccountID, revision: ServiceAccountRevision
    ) async throws {
        let transport = InProcessChatTransport(endpoint: endpoint, context: context)
        let version = try await transport.negotiate(.current)
        let header = ServiceRequestHeader(
            requestID: .init("inactive-events"), accountID: account,
            accountRevision: revision, version: version
        )
        let unbound = try ServiceRequest(header: header, payload: ReadEvents(cursor: nil, limit: 256))
        await #expect(throws: ServiceFailure.overloaded) { try await transport.events(unbound) }
        let forged = try ServiceRequest(
            header: header, payload: ReadEvents(cursor: nil, limit: 256, clientAttachmentID: .init("forged"))
        )
        await #expect(throws: ServiceFailure.clientAttachmentExpired) { try await transport.events(forged) }
    }

    private func verifyCommandRefusesInactiveCache(
        _ client: AccountClient, account: ConnectedAccountID, revision: ServiceAccountRevision
    ) async throws {
        let operation = ServiceOperationID("native-inactive-command")
        let command = SendCommand(operationID: operation, command: .sendMessage(
            conversationID: .init("fixture-conversation"), threadID: nil, text: "Fixture", localID: nil
        ))
        await #expect(throws: ServiceFailure.overloaded) {
            try await client.call(command, account: account, revision: revision)
        }
        await #expect(throws: ServiceFailure.operationUnknown) {
            try await client.call(GetOperation(operationID: operation), account: account, revision: revision)
        }
    }

    private func verifyBinaryRefusesInactiveCache(
        _ endpoint: NativeServiceEndpoint, _ context: ServiceSessionContext,
        account: ConnectedAccountID, revision: ServiceAccountRevision
    ) async throws {
        let transport = InProcessChatTransport(endpoint: endpoint, context: context)
        let version = try await transport.negotiate(.current)
        let request = try ServiceRequest(header: .init(
            requestID: .init("inactive-chunk"), accountID: account,
            accountRevision: revision, version: version
        ), payload: WriteTransferChunk(transferID: .init("inactive-transfer"), offset: 0, count: 3))
        let reply = try await transport.exchangeBinary(request, body: Data([0, 255, 127]))
        #expect(reply.body.isEmpty)
        #expect(throws: ServiceFailure.overloaded) { try reply.response.value(for: WriteTransferChunk.self) }
        let header = try ServiceCodec.encode(request)
        let oversized = Data(repeating: 0, count: ServiceBinaryLimits.maximumChunkBytes + 1)
        await #expect(throws: ServiceFailure.frameTooLarge) {
            try await endpoint.binary(header, body: oversized, context: context)
        }
    }

    private func verifyWatchReceivesPolicyChange(_ client: AccountClient, account: ConnectedAccountID)
        async throws -> AccountPolicy {
        let watch = try await client.states()
        var reader = watch.makeAsyncIterator()
        let initial = try #require(try await reader.next())
        let current = try await client.call(GetDefaultPolicy())
        let saved = try await client.call(SetDefaultPolicy(
            rule: .init(sound: .system), expectedRevision: current.revision
        ))
        let updated = try #require(try await reader.next())
        #expect(initial.accounts.first { $0.id == account }?.policyRevision !=
                updated.accounts.first { $0.id == account }?.policyRevision)
        return saved
    }

    private func verifyCookiePort(
        _ endpoint: NativeServiceEndpoint, account: ConnectedAccountID, revision: ServiceAccountRevision
    ) async throws {
        let log = CookieScopeLog()
        func bootstrap(_ revision: ServiceAccountRevision) -> NativeGoogleBootstrap {
            NativeGoogleBootstrap(account: account, revision: revision, accountIndex: 2,
                                  userAgent: "fixture", apiKey: "fixture", xsrfToken: nil)
        }
        var refused: RefusingCookies? = RefusingCookies(log)
        weak var refusedLifetime = refused
        await #expect(throws: ServiceFailure.staleAccount) {
            try await endpoint.startGoogle(bootstrap(.init("obsolete")), cookies: try #require(refused))
        }
        refused = nil
        #expect(refusedLifetime == nil)
        #expect(log.scopes.withLock { $0.isEmpty })

        var cookies: RefusingCookies? = RefusingCookies(log)
        weak var portLifetime = cookies
        try await endpoint.startGoogle(bootstrap(revision), cookies: try #require(cookies))
        cookies = nil
        let deadline = ContinuousClock.now + .seconds(3)
        while log.scopes.withLock({ $0.isEmpty }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        let url = try #require(log.scopes.withLock { $0.first })
        #expect(url.scheme == "https")
        #expect(url.host() == "chat.google.com")
        #expect(url.query() == nil)
        #expect(url.path() == "/u/2/api/get_self_user_status")
        try await endpoint.stopGoogle(account)
        #expect(portLifetime == nil)
    }
}

private final class CookieScopeLog: Sendable {
    let scopes = Mutex<[URL]>([])
}

private final class RefusingCookies: NativeGoogleCookies {
    private let log: CookieScopeLog

    init(_ log: CookieScopeLog) {
        self.log = log
    }

    func header(for scope: URL) throws -> String? {
        log.scopes.withLock { $0.append(scope) }
        throw ServiceFailure.authenticationRequired
    }

    func absorb(_: [Data], from _: URL) throws {
        Issue.record("A refused credential read must stop before the request")
    }
}
