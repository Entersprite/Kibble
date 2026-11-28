import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableRegistryCore {
    static func initialize(in db: Database) throws {
        let decoder = RegistryLinkMigrationDecoder()
        defer { withExtendedLifetime(decoder) {} }
        let status = try kibble_storage_initialize_registry(
            DurableStorageCore.connection(db), Unmanaged.passUnretained(decoder).toOpaque(), inspectLegacyLink
        )
        try DurableStorageCore.check(status, codecError: decoder.error)
    }

    static func links(in db: Database) throws -> [AccountLinkRecord] {
        let decoder = LinkRows()
        defer { withExtendedLifetime(decoder) {} }
        let status = try kibble_storage_registry_links(
            DurableStorageCore.connection(db), Unmanaged.passUnretained(decoder).toOpaque(), readLink
        )
        try DurableStorageCore.check(status, codecError: decoder.error)
        return decoder.links
    }

    static func link(_ id: AccountLinkID, in db: Database) throws -> AccountLinkRecord? {
        let decoder = LinkRows()
        defer { withExtendedLifetime(decoder) {} }
        let connection = try DurableStorageCore.connection(db)
        let status = Data(id.rawValue.utf8).withStorageBytes {
            kibble_storage_registry_link(
                connection, $0, Unmanaged.passUnretained(decoder).toOpaque(), readLink
            )
        }
        try DurableStorageCore.check(status, codecError: decoder.error)
        return decoder.links.first
    }

    static func saveLink(_ link: AccountLinkRecord, in db: Database) throws {
        let decoder = LinkRows(expected: link)
        let id = Data(link.id.rawValue.utf8) as NSData
        let principal = Data(link.principalID.rawValue.utf8) as NSData
        let device = Data(link.deviceID.rawValue.utf8) as NSData
        let operation = Data(link.operationID.rawValue.utf8) as NSData
        let record = try ServiceCodec.encode(link) as NSData
        let phase = Data(link.phase.utf8) as NSData
        defer { withExtendedLifetime((decoder, id, principal, device, operation, record, phase)) {} }
        let birth = ClientOperationID.createdAt(link.operationID.rawValue)?.timeIntervalSince1970
        let input = KibbleRegistryLink(
            id: id.storageBytes, principal: principal.storageBytes, device: device.storageBytes,
            operation: operation.storageBytes, record: record.storageBytes, phase: phase.storageBytes,
            birth: birth ?? 0, has_birth: birth != nil
        )
        let status = try kibble_storage_registry_save_link(
            DurableStorageCore.connection(db), input, Unmanaged.passUnretained(decoder).toOpaque(), readLink
        )
        try DurableStorageCore.check(status, codecError: decoder.error)
    }

    static func pruneLinks(
        limits: AccountRetentionLimits, now: Date, in db: Database
    ) throws -> [AccountLinkID] {
        let decoder = LinkRows()
        defer { withExtendedLifetime(decoder) {} }
        let status = try kibble_storage_registry_prune_links(
            DurableStorageCore.connection(db), DurableStorageCore.nativeLimits(limits),
            now.timeIntervalSince1970,
            Unmanaged.passUnretained(decoder).toOpaque(), readPrunedLinkID
        )
        try DurableStorageCore.check(status, codecError: decoder.error)
        return decoder.pruned
    }

    static func admitLink(
        _ id: ServiceOperationID, principal: ServicePrincipalID, limits: AccountRetentionLimits,
        now: Date, in db: Database
    ) throws {
        let connection = try DurableStorageCore.connection(db)
        let birth = DurableStorageCore.birth(of: id.rawValue)
        let status = Data(id.rawValue.utf8).withStorageBytes { id in
            Data(principal.rawValue.utf8).withStorageBytes { principal in
                kibble_storage_registry_admit_link(
                    connection,
                    KibbleLinkAdmission(
                        id: id, principal: principal, birth: birth.time, birth_kind: birth.kind
                    ),
                    DurableStorageCore.nativeLimits(limits), now.timeIntervalSince1970
                )
            }
        }
        try DurableStorageCore.check(status)
    }

    static func sameLinkIntent(_ lhs: AccountLinkRecord, _ rhs: AccountLinkRecord) -> Bool {
        lhs.id == rhs.id && lhs.principalID == rhs.principalID && lhs.deviceID == rhs.deviceID &&
            lhs.operationID == rhs.operationID && lhs.accountID == rhs.accountID &&
            lhs.targetAccountID == rhs.targetAccountID && lhs.generation == rhs.generation &&
            lhs.previousGeneration == rhs.previousGeneration && lhs.expiresAt == rhs.expiresAt &&
            lhs.removalRevision == rhs.removalRevision
    }
}

private final class RegistryLinkMigrationDecoder {
    var phase = NSData()
    var error: (any Error)?
}

private func inspectLegacyLink(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes)
    -> KibbleLegacyLinkFields {
    guard let context else { return KibbleLegacyLinkFields() }
    let decoder = Unmanaged<RegistryLinkMigrationDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        let link = try ServiceCodec.decode(AccountLinkRecord.self, from: data)
        decoder.phase = Data(link.phase.utf8) as NSData
        let birth = ClientOperationID.createdAt(link.operationID.rawValue)?.timeIntervalSince1970
        return KibbleLegacyLinkFields(
            phase: decoder.phase.storageBytes,
            birth: KibbleStorageOptionalTime(value: birth ?? 0, present: birth != nil), valid: true
        )
    } catch {
        decoder.error = error
        return KibbleLegacyLinkFields()
    }
}

private final class LinkRows {
    let expected: AccountLinkRecord?
    var links: [AccountLinkRecord] = []
    var pruned: [AccountLinkID] = []
    var error: (any Error)?

    init(expected: AccountLinkRecord? = nil) {
        self.expected = expected
    }
}

private func readLink(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<LinkRows>.fromOpaque(context).takeUnretainedValue()
    do {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        let link = try ServiceCodec.decode(AccountLinkRecord.self, from: data)
        if let expected = decoder.expected {
            guard DurableRegistryCore.sameLinkIntent(link, expected) else {
                throw ServiceFailure.operationConflict
            }
        } else {
            decoder.links.append(link)
        }
        return true
    } catch {
        decoder.error = error
        return false
    }
}

private func readPrunedLinkID(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<LinkRows>.fromOpaque(context).takeUnretainedValue()
    let raw = UnsafeBufferPointer(start: bytes.data, count: bytes.count)
    decoder.pruned.append(AccountLinkID(String(decoding: raw, as: UTF8.self)))
    return true
}
