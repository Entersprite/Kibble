import ChatKit
import Foundation
import GChatBridgeCore
import Synchronization
import URLSessionTransport

/// A verified vault generation and its scoped cookie port for a native provider.
/// Token values are consumed only by the platform's provider startup bridge.
public final class NativeGoogleCredentials: Sendable, CustomStringConvertible, CustomDebugStringConvertible {
    public let identity: ChatKit.Member.ID
    public let generation: String
    public let accountIndex: UInt32?
    public let userAgent: String
    public let apiKey: String
    public let xsrfToken: String?
    public let punctualKey: String?
    public let batch: Batch?

    /// Page values for the verified account's browser RPC session.
    public struct Batch: Encodable, Sendable, CustomStringConvertible, CustomDebugStringConvertible {
        private let token: String
        private let sessionID: String
        private let buildLabel: String
        private let language: String

        fileprivate init(_ context: BatchExecuteContext) {
            token = context.token
            sessionID = context.sessionID
            buildLabel = context.buildLabel
            language = context.language
        }

        public var description: String {
            "NativeGoogleCredentials.Batch"
        }

        public var debugDescription: String {
            description
        }
    }

    private struct State: Sendable {
        var jar: ScopedCookieJar
        var accepting = true
        var pending: SessionCookies?
        var writer: Task<Void, Never>?
    }

    private let state: Mutex<State>
    private let lease: NativeProviderLease
    private let persist: @Sendable (SessionCookies) async -> Void

    fileprivate init(
        identity: ChatKit.Member.ID, generation: String, accountIndex: UInt32?, userAgent: String,
        xsrfToken: String?, punctualKey: String?, batch: Batch?, cookies: SessionCookies,
        lease: NativeProviderLease,
        persist: @escaping @Sendable (SessionCookies) async -> Void
    ) {
        self.identity = identity
        self.generation = generation
        self.accountIndex = accountIndex
        self.userAgent = userAgent
        apiKey = APIRequests.defaultAPIKey
        self.xsrfToken = xsrfToken
        self.punctualKey = punctualKey
        self.batch = batch
        state = Mutex(State(jar: ScopedCookieJar(cookies)))
        self.lease = lease
        self.persist = persist
    }

    public var description: String {
        "NativeGoogleCredentials"
    }

    public var debugDescription: String {
        description
    }

    public var isActive: Bool {
        state.withLock { $0.accepting && lease.isActive }
    }

    public func header(for scope: URL) throws -> String? {
        try state.withLock { state in
            guard state.accepting, lease.isActive else { throw SessionCustodyError.sessionChanged }
            return state.jar.header(for: scope)
        }
    }

    public func absorb(_ fields: [Data], from scope: URL) throws {
        let fields = fields.compactMap { String(data: $0, encoding: .utf8) }
        try state.withLock { state in
            guard state.accepting, lease.isActive else { throw SessionCustodyError.sessionChanged }
            guard let rotated = state.jar.absorb(fields, from: scope) else { return }
            state.pending = rotated
            if state.writer == nil {
                state.writer = Task { await writeRotations() }
            }
        }
    }

    /// The owner stops provider I/O before closing. A queued rotation stays
    /// bound to the old capture even if the vault is retired while it drains.
    public func close() async {
        let writer = state.withLock { state in
            state.accepting = false
            return state.writer
        }
        await writer?.value
        lease.invalidate()
    }

    private func writeRotations() async {
        while let rotation = state.withLock({ state in
            let pending = state.pending
            state.pending = nil
            if pending == nil {
                state.writer = nil
            }
            return pending
        }) {
            await persist(rotation)
        }
    }

    deinit {
        lease.invalidate()
    }
}

final class NativeProviderLease: Sendable {
    private let active = Mutex(true)

    var isActive: Bool {
        active.withLock { $0 }
    }

    func invalidate() {
        active.withLock { $0 = false }
    }
}

public extension KeychainCredentialStore {
    func prepareNativeProvider(expectedIdentity: ChatKit.Member.ID) async throws -> NativeGoogleCredentials {
        try await prepareNativeProvider(expectedIdentity: expectedIdentity, transport: URLSessionTransport())
    }
}

extension KeychainCredentialStore {
    func prepareNativeProvider(
        expectedIdentity: ChatKit.Member.ID, transport: any HTTPTransport,
        endpoints: ChatEndpoints = ChatEndpoints()
    ) async throws -> NativeGoogleCredentials {
        guard let capture = try snapshot(), let generation = capture.generation,
              capture.verifiedIdentity == expectedIdentity.rawValue else {
            throw ChatError.notAuthenticated
        }
        guard nativeProviderLease?.isActive != true else { throw SessionCustodyError.occupied }
        let accountIndex = try Self.nativeAccountIndex(endpoints.account)
        let lease = NativeProviderLease()
        nativeProviderLease = lease
        do {
            let response = try await Bootstrap(transport: transport).prepare(
                cookies: capture.session.credential, endpoints: endpoints
            )
            try Task.checkCancellation()
            guard response.wiz.isSignedIn else { throw ChatError.notAuthenticated }
            var current = try nativeSnapshot(expected: capture, lease: lease)
            if let rotations = response.rotations {
                try replaceCredential(with: rotations, belongingTo: current)
                current = try nativeSnapshot(expected: capture, lease: lease)
            }
            return NativeGoogleCredentials(
                identity: expectedIdentity, generation: generation, accountIndex: accountIndex,
                userAgent: endpoints.userAgent, xsrfToken: response.wiz.xsrfToken,
                punctualKey: response.wiz.punctualKey,
                batch: BatchExecuteContext(response.wiz).map(NativeGoogleCredentials.Batch.init),
                cookies: current.session.credential, lease: lease,
                persist: { [self] cookies in
                    _ = try? await persistNativeRotation(cookies, expected: capture, lease: lease)
                }
            )
        } catch {
            lease.invalidate()
            if let failure = error as? BootstrapFailure {
                switch failure {
                case .signInRedirect, .unexpectedStatus(401): throw ChatError.notAuthenticated
                default: break
                }
            }
            throw error
        }
    }

    private func nativeSnapshot(
        expected: CredentialSnapshot, lease: NativeProviderLease
    ) throws -> CredentialSnapshot {
        guard nativeProviderLease === lease, lease.isActive,
              let current = try snapshot(), current.matches(expected),
              current.verifiedIdentity == expected.verifiedIdentity,
              current.sourceGeneration == expected.sourceGeneration else {
            throw SessionCustodyError.sessionChanged
        }
        return current
    }

    private func persistNativeRotation(
        _ cookies: SessionCookies, expected: CredentialSnapshot, lease: NativeProviderLease
    ) throws {
        let current = try nativeSnapshot(expected: expected, lease: lease)
        try replaceCredential(with: cookies, belongingTo: current)
    }

    private static func nativeAccountIndex(_ account: ChatEndpoints.Account) throws -> UInt32? {
        switch account {
        case .none: return nil
        case let .index(index):
            guard let native = UInt32(exactly: index) else { throw SessionCustodyError.sessionChanged }
            return native
        }
    }
}
