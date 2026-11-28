import ChatKit
import Foundation
import GChatBridgeCore
import Testing
@testable import LocalBridgeBackend

struct SessionCustodyTests {
    private final class Secrets: SecretStorage, @unchecked Sendable {
        private let lock = NSLock()
        private var data: [String: Data] = [:]
        func read(account: String) -> Data? {
            lock.withLock { data[account] }
        }

        func write(_ value: Data, account: String) {
            lock.withLock { data[account] = value }
        }

        func delete(account: String) {
            lock.withLock { data[account] = nil }
        }
    }

    private func session(_ value: String = "initial") throws -> StoredSession {
        try StoredSession(
            credential: #require(SessionCookies(header: "SID=\(value)")),
            capturedAt: Date(timeIntervalSince1970: 1_700_000_000), expiresAt: nil
        )
    }

    private func transport() throws -> ScriptedTransport {
        var response = GetSelfUserStatusResponse()
        response.userStatus.userID.id = "verified-self"
        return try ScriptedTransport([
            ScriptedTransport.ok(LocalBridgeBackendTests.shell(app: "DynamiteWebUi")),
            .success(HTTPResponse(status: 200, headers: HTTPHeaders([]), body: response.serializedBytes()))
        ])
    }

    @Test func identicalCaptureDatesDoNotLetOldRotationsOrMeetMergeReachANewLogin() async throws {
        let store = KeychainCredentialStore(storage: Secrets(), account: "capture")
        try await store.store(session())
        let prior = try #require(try await store.snapshot())
        try await store.store(session("replacement"))
        try await store.replaceCredential(
            with: #require(SessionCookies(header: "SID=stale")),
            belongingTo: prior
        )
        #expect(try await store.currentSession()?.credential["SID"] == "replacement")
        await #expect(throws: MeetWebCaptureError.sessionChangedDuringVerification) {
            try await store.mergeMeetCookies([
                .init(name: "MOSID", value: "meet", domain: "meet.google.com", path: "/")
            ], expected: prior)
        }
    }

    @Test func verificationInstallsInAnotherSlotAndCookieRotationKeepsItsGeneration() async throws {
        let secrets = Secrets()
        let staging = KeychainCredentialStore(storage: secrets, account: "staging")
        try await staging.store(session())
        let verified = try await staging.verify(transport: transport())
        #expect(verified.selfID.rawValue == "verified-self")
        try await staging.replaceCredential(with: #require(SessionCookies(header: "SID=rotated")))
        let destination = KeychainCredentialStore(storage: secrets, account: "account/generation")
        try await destination.install(verified, generation: "generation")
        try await destination.install(verified, generation: "generation")
        let bound = KeychainCredentialStore(
            storage: secrets,
            account: "account/generation",
            expectedGeneration: "generation"
        )
        let capture = try #require(try await bound.snapshot())
        #expect(try await bound.installedIdentity()?.rawValue == "verified-self")
        #expect(capture.session.credential["SID"] == "rotated")
        try await bound.replaceCredential(
            with: #require(SessionCookies(header: "SID=next")),
            belongingTo: capture
        )
        #expect(try await bound.snapshot()?.generation == "generation")
        #expect(try await staging.currentSession()?.credential["SID"] == "rotated")
    }

    @Test func changedCaptureCannotInstallAndOccupiedSlotCannotBeReplaced() async throws {
        let secrets = Secrets()
        let staging = KeychainCredentialStore(storage: secrets, account: "staging")
        let destination = KeychainCredentialStore(storage: secrets, account: "destination")
        try await staging.store(session())
        let verified = try await staging.verify(transport: transport())
        try await destination.store(session("occupied"))
        await #expect(throws: SessionCustodyError.occupied) {
            try await destination.install(verified, generation: "fresh")
        }
        try await staging.store(session("replacement"))
        let empty = KeychainCredentialStore(storage: secrets, account: "empty")
        await #expect(throws: SessionCustodyError.sessionChanged) {
            try await empty.install(verified, generation: "fresh")
        }
        #expect(try await empty.currentSession() == nil)
        #expect(try await destination.currentSession()?.credential["SID"] == "occupied")
    }

    @Test func boundRuntimeCannotReadWriteOrEraseAnotherGeneration() async throws {
        let secrets = Secrets()
        let store = KeychainCredentialStore(storage: secrets, account: "slot")
        try await store.store(session())
        let capture = try #require(try await store.snapshot())
        let bound = KeychainCredentialStore(
            storage: secrets,
            account: "slot",
            expectedGeneration: capture.generation
        )
        try await store.store(session("replacement"))
        await #expect(throws: SessionCustodyError.sessionChanged) { try await bound.currentSession() }
        await #expect(throws: SessionCustodyError.sessionChanged) { try await bound.store(session()) }
        await #expect(throws: SessionCustodyError.sessionChanged) { try await bound.invalidate() }
        #expect(try await store.currentSession()?.credential["SID"] == "replacement")
    }

    @Test func legacyBlobCanBeVerifiedAndAdoptedWithoutChangingTheOriginal() async throws {
        let secrets = Secrets()
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .secondsSince1970
        let original = try encoder.encode(session())
        secrets.write(original, account: "primary")
        let legacy = KeychainCredentialStore(storage: secrets, account: "primary")
        let verified = try await legacy.verify(transport: transport())
        let destination = KeychainCredentialStore(storage: secrets, account: "new-account/generation")
        try await destination.install(verified, generation: "generation")
        #expect(secrets.read(account: "primary") == original)
        #expect(try await destination.currentSession() == legacy.currentSession())
    }

    @Test func nativeCookiePortScopesRotationsAndDrainsThemToTheVerifiedCapture() async throws {
        let secrets = Secrets()
        let bound = try await installNativeCapture(in: secrets)
        let capture = try #require(try await bound.snapshot())
        let shell = try #require(URL(string: "https://chat.google.com/u/0/mole/world"))
        let otherAccount = try #require(URL(string: "https://chat.google.com/u/1/mole/world"))
        let unrelated = try #require(URL(string: "https://unrelated.example/"))
        let meet = try #require(URL(string: "https://meet.google.com/"))
        _ = try await bound.mergeMeetCookies([
            .init(name: "MOSID", value: "meet", domain: "meet.google.com", path: "/")
        ], expected: capture)
        let pageKeys = #""SNlM0e":"fixture-at","FdrFJe":"fixture-session","# +
            #""Tzliq":"fixture-directory","cfb2h""#
        let bootstrap = LocalBridgeBackendTests.shell(app: "DynamiteWebUi")
            .replacingOccurrences(of: #""cfb2h""#, with: pageKeys)
        let response = ScriptedTransport([.success(HTTPResponse(
            status: 200,
            headers: HTTPHeaders([("Set-Cookie", "SID=bootstrap; Path=/")]),
            body: Data(bootstrap.utf8),
            url: shell
        ))])
        let identity = ChatKit.Member.ID(rawValue: "verified-self")
        let credentials = try await bound.prepareNativeProvider(
            expectedIdentity: identity, transport: response
        )
        #expect(credentials.identity == identity)
        #expect(credentials.generation == "generation")
        #expect(credentials.accountIndex == 0 && credentials.punctualKey == "fixture-directory")
        #expect(credentials.xsrfToken == String(repeating: "t", count: 42))
        try verifyBatchBootstrap(credentials)
        #expect(try credentials.header(for: shell) == "SID=bootstrap")
        #expect(try credentials.header(for: unrelated) == nil)
        #expect(try await bound.currentSession()?.credential["SID"] == "bootstrap")
        await #expect(throws: SessionCustodyError.occupied) {
            _ = try await bound.prepareNativeProvider(
                expectedIdentity: identity, transport: ScriptedTransport([])
            )
        }
        try credentials.absorb([Data("COMPASS=account; Path=/u/0".utf8)], from: shell)
        try credentials.absorb([Data("SID=runtime; Path=/".utf8)], from: shell)
        #expect(try credentials.header(for: shell)?.contains("COMPASS=account") == true)
        #expect(try credentials.header(for: otherAccount) == "SID=runtime")
        await credentials.close()
        #expect(throws: SessionCustodyError.sessionChanged) { try credentials.header(for: shell) }
        let stored = try #require(try await bound.snapshot())
        #expect(stored.generation == capture.generation)
        #expect(stored.verifiedIdentity == capture.verifiedIdentity)
        #expect(stored.session.capturedAt == capture.session.capturedAt)
        #expect(stored.session.credential["SID"] == "runtime")
        #expect(stored.session.credential["COMPASS"] == "account")
        #expect(stored.session.credential.header(for: meet) == "MOSID=meet")
    }

    @Test func nativeCookiePortRefusesAnUnverifiedIdentityAndRemainsFencedAfterRetirement() async throws {
        let secrets = Secrets()
        let bound = try await installNativeCapture(in: secrets)
        await #expect(throws: ChatError.notAuthenticated) {
            _ = try await bound.prepareNativeProvider(
                expectedIdentity: .init(rawValue: "another-self"), transport: ScriptedTransport([])
            )
        }
        let response = ScriptedTransport([
            ScriptedTransport.ok(LocalBridgeBackendTests.shell(app: "DynamiteWebUi"))
        ])
        let credentials = try await bound.prepareNativeProvider(
            expectedIdentity: .init(rawValue: "verified-self"),
            transport: response
        )
        #expect(credentials.batch == nil)
        let shell = try #require(URL(string: "https://chat.google.com/u/0/mole/world"))
        try credentials.absorb([Data("SID=pending; Path=/".utf8)], from: shell)
        try await bound.retire()
        #expect(throws: SessionCustodyError.sessionChanged) {
            try credentials.absorb([Data("SID=late; Path=/".utf8)], from: shell)
        }
        await credentials.close()
        #expect(secrets.read(account: "destination") == nil)
    }

    private func verifyBatchBootstrap(_ credentials: NativeGoogleCredentials) throws {
        let batch = try #require(credentials.batch)
        let context = try JSONDecoder().decode([String: String].self, from: JSONEncoder().encode(batch))
        #expect(context == [
            "token": "fixture-at", "sessionID": "fixture-session", "buildLabel": "boq_x", "language": "en"
        ])
    }

    private func installNativeCapture(in secrets: Secrets) async throws -> KeychainCredentialStore {
        let staging = KeychainCredentialStore(storage: secrets, account: "staging")
        try await staging.store(session())
        let verified = try await staging.verify(transport: transport())
        let bound = KeychainCredentialStore(
            storage: secrets, account: "destination", expectedGeneration: "generation"
        )
        try await bound.install(verified, generation: "generation")
        return bound
    }
}
