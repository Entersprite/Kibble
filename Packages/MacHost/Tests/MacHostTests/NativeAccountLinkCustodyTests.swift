import ChatAPI
import ChatKit
import ChatService
import ChatServiceStorage
import Foundation
import InProcessChatTransport
import LocalBridgeBackend
@testable import MacHost
import ServiceClient
import Testing

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct NativeAccountLinkCustodyTests {
    @Test func committedLinkResumesCleanupWithoutReinstalling() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let custody = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("link-test"))
        try await endpoint.enableAccountCustody(custody)
        let client = client(endpoint)
        let link = try await client.beginLink(operationID: .init("install"))
        await custody.refuseNextDiscard()
        await #expect(throws: ServiceFailure.accountCleanupPending) { try await client.completeLink(link.id) }
        #expect(try await client.link(link.id).phase == "committed")
        #expect(try await client.accounts().map(\.id) == [link.accountID])
        #expect(await custody.effects() == [.verify, .install, .discard])
        await endpoint.shutdown()

        let reopened = try NativeServiceEndpoint(directory: directory, instanceID: .init("link-test"))
        try await reopened.enableAccountCustody(custody)
        let restored = self.client(reopened)
        let completed = try await waitForCompleted(link.id, client: restored)
        #expect(completed.accountID == link.accountID)
        #expect(try await restored.cancelLink(link.id) == completed)
        #expect(await custody.effects() == [.verify, .install, .discard, .discard])
        await reopened.shutdown()
    }

    @Test func duplicateAndCanceledLinksRetireOnlyTheirOwnCandidate() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let custody = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("link-test"))
        try await endpoint.enableAccountCustody(custody)
        let client = client(endpoint)
        let link = try await client.beginLink(operationID: .init("install"))
        #expect(try await client.completeLink(link.id).phase == "completed")

        let duplicate = try await client.beginLink(operationID: .init("duplicate"))
        let duplicateIntent = try await endpoint.captureIntent(duplicate.id, context: context)
        let matched = try await client.completeLink(duplicate.id)
        #expect(matched.phase == "alreadyConnected")
        #expect(matched.accountID == link.accountID)
        let cancel = try await client.beginLink(operationID: .init("cancel"))
        let canceledIntent = try await endpoint.captureIntent(cancel.id, context: context)
        #expect(try await client.cancelLink(cancel.id).phase == "canceled")
        #expect(try await client.accounts().map(\.id) == [link.accountID])
        #expect(await custody.effects() == [
            .verify, .install, .discard, .verify, .discard,
            .erase(duplicate.accountID, duplicateIntent.generation),
            .discard, .erase(cancel.accountID, canceledIntent.generation)
        ])
        await endpoint.shutdown()
    }

    @Test func reconnectChecksIdentityAndPreservesDesiredEnablement() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let custody = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("link-test"))
        try await endpoint.enableAccountCustody(custody)
        let client = client(endpoint)
        let original = try await client.beginLink(operationID: .init("install"))
        let first = try await endpoint.captureIntent(original.id, context: context)
        _ = try await client.completeLink(original.id)
        let account = try await client.setEnabled(false, account: original.accountID)

        let link = try await client.beginLink(operationID: .init("reconnect"), replacing: account.id)
        await custody.setIdentity(.init("wrong-person"))
        await #expect(throws: ServiceFailure.wrongIdentity) { try await client.completeLink(link.id) }
        #expect(try await client.link(link.id).phase == "pendingCapture")
        #expect(try await client.accounts().first?.revision == account.revision)
        await custody.setIdentity(.init("fixture-person"))
        #expect(try await client.completeLink(link.id).phase == "completed")
        let updated = try #require(try await client.accounts().first)
        #expect(updated.id == account.id && updated.selfID == account.selfID)
        #expect(updated.revision != account.revision && updated.isEnabled == false)
        #expect(await custody.effects().last == .erase(account.id, first.generation))
        await endpoint.shutdown()
    }

    @Test func signOutResumesAfterVaultFailureAndKeepsSettings() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let vault = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("teardown-test"))
        try await endpoint.enableAccountCustody(vault)
        let client = client(endpoint)
        let link = try await client.beginLink(operationID: .init("install"))
        let intent = try await endpoint.captureIntent(link.id, context: context)
        _ = try await client.completeLink(link.id)
        let policy = try await savePolicyForTest(client, account: link.accountID)
        let caches = try seedCaches(directory, account: link.accountID)
        await vault.refuseNextErase()
        await #expect(throws: ServiceFailure.accountCleanupPending) {
            try await client.signOut(link.accountID)
        }
        #expect(try await client.accounts().first?.authenticationState == "erasing")
        #expect(try await endpoint.googleStartTargets().isEmpty)
        #expect(caches.allSatisfy { FileManager.default.fileExists(atPath: $0.path) })
        await endpoint.shutdown()

        let reopened = try NativeServiceEndpoint(directory: directory, instanceID: .init("teardown-test"))
        try await reopened.enableAccountCustody(vault)
        let restored = self.client(reopened)
        let account = try await waitForSignOut(link.accountID, client: restored)
        #expect(account.isEnabled && account.authenticationState == "required")
        #expect(caches.allSatisfy { !FileManager.default.fileExists(atPath: $0.path) })
        #expect(try await restored.call(GetAccountPolicy(), account: account.id) == policy)
        #expect(try await restored.retryRecovery(account.id) == account)
        #expect(await vault.effects() == [
            .verify, .install, .discard,
            .erase(account.id, intent.generation), .erase(account.id, intent.generation)
        ])
        await reopened.shutdown()
    }

    @Test func missingCredentialPreparationRequiresReconnectOnlyForTheCurrentBinding() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let instance = ServiceInstanceID("prepare-test")
        let vault = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: instance)
        try await endpoint.enableAccountCustody(vault)
        let client = client(endpoint)
        let link = try await client.beginLink(operationID: .init("install"))
        _ = try await client.completeLink(link.id)
        let target = try #require(try await endpoint.googleStartTargets().first)
        let stale = NativeGoogleStartTarget(
            account: target.account, revision: target.revision, selfID: target.selfID,
            credentialGeneration: "old-generation"
        )
        await #expect(throws: ServiceFailure.staleAccount) {
            try await endpoint.reportGooglePreparationAuthenticationLoss(stale)
        }
        #expect(try await endpoint.googleStartTargets() == [target])

        let missing = try LocalAccountCustody(storage: MissingNativeSecrets(), instanceID: instance)
        await #expect(throws: ChatError.notAuthenticated) {
            try await SystemLaunchServices.startNativeAccount(target, custody: missing, endpoint: endpoint)
        }
        let account = try await waitForSignOut(link.accountID, client: client)
        #expect(account.isEnabled && account.selfID == target.selfID)
        #expect(try await endpoint.googleStartTargets().isEmpty)
        #expect(await vault.effects() == [
            .verify, .install, .discard, .erase(target.account, target.credentialGeneration)
        ])
        await endpoint.shutdown()
    }

    @Test func accountHostStartsRustForExistingInstallationsAndDrainsBeforeReopen() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let instance = try seedLocalInstallation(directory)
        let installation = NativeAccountInstallation.isolated(MissingNativeSecrets())
        let host = SystemAccountHost(directory: directory, nativeInstallation: installation)
        await host.start()
        let endpoint = try #require(host.nativeService)
        #expect(host.workspace != nil && host.defaultPolicy != nil)
        #expect(host.error == nil && host.service == nil)

        let client = host.workspaceClient(service: endpoint)
        #expect(try await client.serviceInfo().instanceID == instance)
        let account = try await waitForSignOut(.init("existing"), client: client)
        #expect(account.selfID == .init("member") && account.isEnabled)
        let link = try await client.beginLink(operationID: .init("after-start"))
        await host.stop()

        let reopened = SystemAccountHost(directory: directory, nativeInstallation: installation)
        await reopened.start()
        let restoredEndpoint = try #require(reopened.nativeService)
        let restored = reopened.workspaceClient(service: restoredEndpoint)
        #expect(try await restored.serviceInfo().instanceID == instance)
        #expect(try await restored.accounts() == [account])
        #expect(try await restored.pendingLinks() == [link])
        await reopened.stop()
    }

    @Test func rustCreatesTheInstallationIdentityBeforeSwiftOpensTheWorkspace() async throws {
        let root = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let directory = root.appendingPathComponent("Accounts", isDirectory: true)
        let host = SystemAccountHost(
            directory: directory, nativeInstallation: .isolated(MissingNativeSecrets())
        )
        await host.start()
        let endpoint = try #require(host.nativeService)
        let client = host.workspaceClient(service: endpoint)
        let instance = try await client.serviceInfo().instanceID
        #expect(host.workspace != nil && host.error == nil)
        #expect(try await client.accounts().isEmpty)
        #expect(try LocalServiceIdentity.load(in: directory) == instance)
        #expect(throws: ServiceFailure.ownerBusy) { try NativeServiceEndpoint(directory: directory) }
        await host.stop()

        let ownership = try FileServiceOwnership(file: directory.appendingPathComponent("service.lock"))
        let lease = try ownership.acquire()
        #expect(try LocalServiceIdentity.loadOrCreate(in: directory) == instance)
        lease.release()
    }

    @Test func removalCancelsRelatedLinksAndFencesOlderUnverifiedAdds() async throws {
        let directory = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let vault = LinkCustodyFixture()
        let endpoint = try NativeServiceEndpoint(directory: directory, instanceID: .init("teardown-test"))
        try await endpoint.enableAccountCustody(vault, forgetPreferences: { await vault.forget($0) })
        let client = client(endpoint)
        let active = try await client.beginLink(operationID: .init("active"))
        let account = try await endpoint.captureIntent(active.id, context: context)
        _ = try await client.completeLink(active.id)
        _ = try await savePolicyForTest(client, account: active.accountID)
        let related = try await client.beginLink(operationID: .init("reconnect"), replacing: active.accountID)
        let candidate = try await endpoint.captureIntent(related.id, context: context)
        let oldAdd = try await client.beginLink(operationID: .init("before-removal"))

        try await client.remove(active.accountID, forgettingSettings: true)
        #expect(try await client.accounts().isEmpty)
        #expect(try await client.link(related.id).phase == "canceled")
        #expect(await vault.effects().suffix(4) == [
            .discard,
            .erase(active.accountID, candidate.generation), .erase(active.accountID, account.generation),
            .forget(.init("fixture-person"))
        ])
        await #expect(throws: ServiceFailure.staleAccount) { try await client.completeLink(oldAdd.id) }
        #expect(try await client.link(oldAdd.id).phase == "canceled")
        let newAdd = try await client.beginLink(operationID: .init("after-removal"))
        #expect(try await client.completeLink(newAdd.id).phase == "completed")
        let replacement = try await client.call(GetAccountPolicy(), account: newAdd.accountID)
        #expect(replacement.settings.records.isEmpty)
        await endpoint.shutdown()
    }

    private func savePolicyForTest(
        _ client: AccountClient, account: ConnectedAccountID
    ) async throws -> AccountPolicy {
        let current = try await client.call(GetAccountPolicy(), account: account)
        var settings = current.settings
        settings.setRule(.init(sound: .system), for: .global, at: Date(), by: "fixture")
        return try await client.call(SetAccountPolicy(settings: settings, expectedRevision: current.revision),
                                     account: account)
    }

    private func seedCaches(_ directory: URL, account: ConnectedAccountID) throws -> [URL] {
        let name = Data(account.rawValue.utf8).base64EncodedString()
            .replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "+", with: "-")
        return try ["service", "transfers"].map { area in
            let folder = directory.appendingPathComponent(area).appendingPathComponent(name)
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            try Data([0x42]).write(to: folder.appendingPathComponent("fixture"))
            return folder
        }
    }

    private func waitForSignOut(
        _ id: ConnectedAccountID, client: AccountClient
    ) async throws -> AccountSummary {
        let deadline = ContinuousClock.now + .seconds(4)
        while ContinuousClock.now < deadline {
            let account = try await client.accounts().first { $0.id == id }
            if let account, account.authenticationState == "required" { return account }
            try await Task.sleep(for: .milliseconds(20))
        }
        throw ServiceFailure.deadlineExceeded
    }

    private func seedLocalInstallation(_ directory: URL) throws -> ServiceInstanceID {
        let ownership = try FileServiceOwnership(file: directory.appendingPathComponent("service.lock"))
        let lease = try ownership.acquire()
        defer { lease.release() }
        let instance = try LocalServiceIdentity.loadOrCreate(in: directory)
        let registryPath = directory.appendingPathComponent("registry.sqlite").path
        let registry = try SQLiteAccountRegistry(path: registryPath)
        try registry.save(AccountRecord(
            id: .init("existing"), principalID: .init("local-owner"), selfID: .init("member"),
            label: "Existing account", credentialGeneration: "stored-generation"
        ))
        try registry.close()
        return instance
    }

    private var context: ServiceSessionContext {
        ServiceSessionContext(
            principalID: .init("owner"), deviceID: .init("device"), sessionID: .init("session"),
            accounts: [], hasAllAccountAccess: true, canLinkAccounts: true
        )
    }

    private func client(_ endpoint: NativeServiceEndpoint) -> AccountClient {
        AccountClient(transport: InProcessChatTransport(endpoint: endpoint, context: context))
    }

    private func temporaryDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    private func waitForCompleted(
        _ id: AccountLinkID, client: AccountClient
    ) async throws -> AccountLinkSummary {
        let deadline = ContinuousClock.now + .seconds(4)
        while ContinuousClock.now < deadline {
            let result = try await client.link(id)
            if result.phase == "completed" { return result }
            try await Task.sleep(for: .milliseconds(20))
        }
        throw ServiceFailure.deadlineExceeded
    }
}

private struct MissingNativeSecrets: SecretStorage {
    func read(account _: String) throws -> Data? { nil }

    func write(_: Data, account _: String) throws { throw ServiceFailure.internalFailure }

    func delete(account _: String) throws {}
}

private actor LinkCustodyFixture: AccountLinkCustody {
    enum Effect: Equatable {
        case verify, install, discard, erase(ConnectedAccountID, String), forget(Member.ID)
    }

    private var log: [Effect] = []
    private var shouldFail = false
    private var shouldFailErase = false
    private var identity = Member.ID("fixture-person")

    func refuseNextDiscard() { shouldFail = true }
    func refuseNextErase() { shouldFailErase = true }
    func setIdentity(_ member: Member.ID) { identity = member }
    func effects() -> [Effect] { log }

    func verify(_ link: AccountLinkRecord) -> VerifiedLinkIdentity {
        log.append(.verify)
        return .init(selfID: identity, label: "Fixture")
    }

    func install(_ link: AccountLinkRecord) throws {
        guard link.selfID == identity else { throw ServiceFailure.wrongIdentity }
        log.append(.install)
    }

    func discardStaging(_ link: AccountLinkRecord) throws {
        log.append(.discard)
        if shouldFail {
            shouldFail = false
            throw ServiceFailure.internalFailure
        }
    }

    func eraseGeneration(account: ConnectedAccountID, generation: String) throws {
        log.append(.erase(account, generation))
        if shouldFailErase {
            shouldFailErase = false
            throw ServiceFailure.internalFailure
        }
    }

    func forget(_ identity: Member.ID) { log.append(.forget(identity)) }
}
