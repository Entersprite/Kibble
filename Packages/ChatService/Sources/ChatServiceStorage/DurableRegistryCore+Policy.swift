import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableRegistryCore {
    static func policy(
        principal: ServicePrincipalID, identity: Member.ID?, in db: Database
    ) throws -> AccountPolicy {
        let strings = StorageText()
        let decoder = PolicyDecoder()
        defer { withExtendedLifetime((strings, decoder)) {} }
        let target = policyTarget(principal: principal, identity: identity, strings: strings)
        let result = try kibble_storage_registry_policy(
            DurableStorageCore.connection(db), target,
            Unmanaged.passUnretained(decoder).toOpaque(), decodePolicy
        )
        try DurableStorageCore.check(result.status, codecError: decoder.error)
        return AccountPolicy(revision: String(result.revision), settings: decoder.settings)
    }

    static func writePolicy(
        _ bytes: Data, principal: ServicePrincipalID, identity: Member.ID?, expectedRevision: String,
        in db: Database
    ) throws -> Int64 {
        let connection = try DurableStorageCore.connection(db)
        let strings = StorageText()
        let decoder = PolicyDecoder()
        defer { withExtendedLifetime((strings, decoder)) {} }
        let target = policyTarget(principal: principal, identity: identity, strings: strings)
        let expected = strings.bytes(expectedRevision)
        let result = bytes.withStorageBytes {
            kibble_storage_write_registry_policy(
                connection, target, expected, $0, Unmanaged.passUnretained(decoder).toOpaque(), decodePolicy
            )
        }
        try DurableStorageCore.check(result.status, codecError: decoder.error)
        return result.revision
    }

    static func forgetPolicy(principal: ServicePrincipalID, identity: Member.ID, in db: Database) throws {
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        try DurableStorageCore.check(kibble_storage_forget_registry_policy(
            DurableStorageCore.connection(db), strings.bytes(principal.rawValue),
            strings.bytes(identity.rawValue)
        ))
    }

    private static func policyTarget(
        principal: ServicePrincipalID, identity: Member.ID?, strings: StorageText
    ) -> KibbleRegistryPolicyTarget {
        KibbleRegistryPolicyTarget(
            principal: strings.bytes(principal.rawValue), identity: strings.optional(identity?.rawValue)
        )
    }
}

private final class PolicyDecoder {
    var settings = NotificationSettings()
    var error: (any Error)?
}

private func decodePolicy(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<PolicyDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        decoder.settings = try ServiceCodec.decode(NotificationSettings.self, from: data)
        return true
    } catch {
        decoder.error = error
        return false
    }
}
