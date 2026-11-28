import ChatAPI
import ChatKit
import Foundation
import KibbleHostFFI
import LocalBridgeBackend

/// Bootstrap data prepared by the trusted account owner for one registry revision.
struct NativeGoogleBootstrap: Encodable, Sendable {
    let account: ConnectedAccountID
    let revision: ServiceAccountRevision
    let accountIndex: UInt32?
    let userAgent: String
    let apiKey: String
    let xsrfToken: String?
    var punctualKey: String?
    var batch: NativeGoogleCredentials.Batch?
}

struct NativeGoogleStartTarget: Codable, Hashable, Sendable {
    let account: ConnectedAccountID
    let revision: ServiceAccountRevision
    let selfID: Member.ID
    let credentialGeneration: String
}

/// Synchronous custody callbacks are serialized on the Rust service thread.
/// Implementations may access scoped credentials without reentering the endpoint.
protocol NativeGoogleCookies: Sendable {
    func header(for scope: URL) throws -> String?
    func absorb(_ fields: [Data], from scope: URL) throws
}

extension NativeGoogleCredentials: NativeGoogleCookies {}

final class NativeGoogleCookiePort {
    private let cookies: any NativeGoogleCookies

    private init(_ cookies: any NativeGoogleCookies) {
        self.cookies = cookies
    }

    /// Rust consumes this single retain, including on startup refusal.
    static func retain(_ cookies: any NativeGoogleCookies) -> KibbleHostCookies {
        KibbleHostCookies(
            user: Unmanaged.passRetained(Self(cookies)).toOpaque(),
            get: { user, scope, output, outputUser in
                guard let user, let scope = scope.scopeURL, let output else { return 1 }
                let port = Unmanaged<NativeGoogleCookiePort>.fromOpaque(user).takeUnretainedValue()
                do {
                    if let header = try port.cookies.header(for: scope) {
                        Data(header.utf8).withHostBytes { output(outputUser, $0) }
                    }
                    return 0
                } catch {
                    return 1
                }
            },
            absorb: { user, scope, fields, count in
                guard let user, let scope = scope.scopeURL, count == 0 || fields != nil else { return 1 }
                let port = Unmanaged<NativeGoogleCookiePort>.fromOpaque(user).takeUnretainedValue()
                let values = UnsafeBufferPointer(start: fields, count: count).map { $0.copiedData }
                do {
                    try port.cookies.absorb(values, from: scope)
                    return 0
                } catch {
                    return 1
                }
            },
            release: { user in
                if let user { Unmanaged<NativeGoogleCookiePort>.fromOpaque(user).release() }
            }
        )
    }
}

private extension KibbleHostBytes {
    var copiedData: Data {
        guard let data, size > 0 else { return Data() }
        return Data(bytes: data, count: size)
    }

    var scopeURL: URL? {
        String(data: copiedData, encoding: .utf8).flatMap { URL(string: $0) }
    }
}
