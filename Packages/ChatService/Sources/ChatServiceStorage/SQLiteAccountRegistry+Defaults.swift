import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

public extension SQLiteAccountRegistry {
    func defaultPolicy(for principal: ServicePrincipalID) throws -> AccountPolicy {
        try database.read { db in try Self.defaultPolicy(for: principal, in: db) }
    }

    func setDefaultPolicy(
        _ rule: NotificationRule, for principal: ServicePrincipalID, expectedRevision: String
    ) throws -> AccountPolicy {
        var settings = NotificationSettings()
        settings.setRule(rule, for: .global, at: retentionClock(), by: "shared-defaults")
        let bytes = try ServiceCodec.encode(settings)
        guard bytes.count <= 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
        return try database.write { db in
            let next = try DurableRegistryCore.writePolicy(
                bytes, principal: principal, identity: nil, expectedRevision: expectedRevision, in: db
            )
            return AccountPolicy(revision: String(next), settings: settings)
        }
    }

    internal static func defaultPolicy(
        for principal: ServicePrincipalID,
        in db: Database
    ) throws -> AccountPolicy {
        try DurableRegistryCore.policy(principal: principal, identity: nil, in: db)
    }
}
