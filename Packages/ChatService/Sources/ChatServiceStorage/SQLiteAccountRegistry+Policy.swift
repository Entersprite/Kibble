import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

public extension SQLiteAccountRegistry {
    func policy(for account: AccountRecord) throws -> AccountPolicy {
        try database.read { db in try Self.composedPolicy(for: account, in: db) }
    }

    func setPolicy(
        _ settings: NotificationSettings,
        for account: AccountRecord,
        expectedRevision: String
    ) throws -> AccountPolicy {
        guard settings.schemaVersion == NotificationSettings.currentSchemaVersion
        else { throw ServiceFailure.unsupportedOperation }
        var settings = settings
        settings.sharedDefaults = nil
        let bytes = try ServiceCodec.encode(settings)
        guard bytes.count <= 1024 * 1024
        else { throw ServiceFailure.frameTooLarge }
        guard Set(settings.records.map(\.scope)).count == settings.records.count
        else { throw ServiceFailure.invalidRequest }
        return try database.write { db in
            _ = try DurableRegistryCore.writePolicy(
                bytes, principal: account.principalID, identity: account.selfID,
                expectedRevision: expectedRevision, in: db
            )
            return try Self.composedPolicy(for: account, in: db)
        }
    }

    func forgetPolicy(for account: AccountRecord) throws {
        try database.write { db in
            try DurableRegistryCore.forgetPolicy(
                principal: account.principalID, identity: account.selfID, in: db
            )
        }
    }

    private static func composedPolicy(for account: AccountRecord, in db: Database) throws -> AccountPolicy {
        let own = try DurableRegistryCore.policy(
            principal: account.principalID, identity: account.selfID, in: db
        )
        let defaults = try defaultPolicy(for: account.principalID, in: db)
        var settings = own.settings
        settings.sharedDefaults = defaults.settings.rule(for: .global)
        let revision = defaults.revision == "0" ? own.revision : own.revision + ":" + defaults.revision
        return AccountPolicy(revision: revision, settings: settings)
    }
}
