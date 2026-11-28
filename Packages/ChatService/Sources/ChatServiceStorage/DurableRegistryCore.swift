import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

enum DurableRegistryCore {
    static func accounts(in db: Database) throws -> [AccountRecord] {
        let decoder = RegistryDecoder()
        defer { withExtendedLifetime(decoder) {} }
        let status = try kibble_storage_registry_accounts(
            DurableStorageCore.connection(db), Unmanaged.passUnretained(decoder).toOpaque(), readAccount
        )
        try DurableStorageCore.check(status, codecError: decoder.error)
        return decoder.accounts
    }

    static func account(_ id: ConnectedAccountID, in db: Database) throws -> AccountRecord? {
        let connection = try DurableStorageCore.connection(db)
        let decoder = RegistryDecoder()
        defer { withExtendedLifetime(decoder) {} }
        let status = Data(id.rawValue.utf8).withStorageBytes {
            kibble_storage_registry_account(
                connection, $0, Unmanaged.passUnretained(decoder).toOpaque(), readAccount
            )
        }
        try DurableStorageCore.check(status, codecError: decoder.error)
        return decoder.accounts.first
    }

    static func save(_ account: AccountRecord, in db: Database) throws {
        let connection = try DurableStorageCore.connection(db)
        let record = try ServiceCodec.encode(account)
        let status = withAccount(account) { identity in
            record.withStorageBytes {
                kibble_storage_registry_save(
                    connection, identity, $0, account.isRemoving, equivalentStorageIDs
                )
            }
        }
        try DurableStorageCore.check(status)
    }

    static func remove(_ id: ConnectedAccountID, in db: Database) throws {
        let connection = try DurableStorageCore.connection(db)
        let stored = try account(id, in: db)
        let status = Data(id.rawValue.utf8).withStorageBytes { id in
            withAccount(stored) {
                kibble_storage_registry_remove(connection, id, $0, stored != nil, equivalentStorageIDs)
            }
        }
        try DurableStorageCore.check(status)
    }

    static func removalRevision(in db: Database) throws -> Int64 {
        let result = try kibble_storage_registry_removal_revision(DurableStorageCore.connection(db))
        try DurableStorageCore.check(result.status)
        return result.revision
    }

    static func validateLink(
        _ principal: ServicePrincipalID, identity: Member.ID, revision: Int64, in db: Database
    ) throws {
        let connection = try DurableStorageCore.connection(db)
        let status = Data(principal.rawValue.utf8).withStorageBytes { principal in
            Data(identity.rawValue.utf8).withStorageBytes { identity in
                kibble_storage_registry_validate_link(connection, principal, identity, revision)
            }
        }
        try DurableStorageCore.check(status)
    }

    private static func withAccount<Result>(
        _ record: AccountRecord?, _ body: (KibbleRegistryAccount) -> Result
    ) -> Result {
        guard let record else { return body(KibbleRegistryAccount()) }
        return Data(record.id.rawValue.utf8).withStorageBytes { id in
            Data(record.principalID.rawValue.utf8).withStorageBytes { principal in
                Data(record.selfID.rawValue.utf8).withStorageBytes { identity in
                    body(KibbleRegistryAccount(id: id, principal: principal, identity: identity))
                }
            }
        }
    }
}

private final class RegistryDecoder {
    var accounts: [AccountRecord] = []
    var error: (any Error)?
}

private func readAccount(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<RegistryDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        try decoder.accounts.append(ServiceCodec.decode(AccountRecord.self, from: data))
        return true
    } catch {
        decoder.error = error
        return false
    }
}
