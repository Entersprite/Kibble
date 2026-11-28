import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

public final class SQLiteAccountRegistry: AccountLinkRegistry, AccountPolicyStore, AccountLinkHistoryStore,
    AccountPolicyForgetting, DefaultPolicyStore, Sendable {
    let database: DatabaseQueue
    let linkRetention: AccountRetentionLimits
    let retentionClock: @Sendable () -> Date

    public init(
        path: String, linkRetention: AccountRetentionLimits = AccountRetentionLimits(),
        retentionClock: @escaping @Sendable () -> Date = { Date() }
    ) throws {
        self.linkRetention = linkRetention; self.retentionClock = retentionClock
        var configuration = Configuration()
        configuration.busyMode = .timeout(5)
        database = try DatabaseQueue(path: path, configuration: configuration)
        try database.write { db in try DurableRegistryCore.initialize(in: db) }
    }

    public func accounts() throws -> [AccountRecord] {
        try database.read { db in try DurableRegistryCore.accounts(in: db) }
    }

    /// The native owner closes the retired service's connection before whole
    /// installation erasure, even if an obsolete client still retains its facade.
    public func close() throws {
        try database.close()
    }

    public func save(_ account: AccountRecord) throws {
        try database.write { db in try Self.save(account, in: db) }
    }

    private static func save(_ account: AccountRecord, in db: Database) throws {
        try DurableRegistryCore.save(account, in: db)
    }

    public func remove(_ account: ConnectedAccountID) throws {
        try database.write { db in try DurableRegistryCore.remove(account, in: db) }
    }

    public func links() throws -> [AccountLinkRecord] {
        try database.read { db in try DurableRegistryCore.links(in: db) }
    }

    public func saveLink(_ link: AccountLinkRecord) throws {
        try database.write { db in try DurableRegistryCore.saveLink(link, in: db) }
    }

    public func commitLink(_ link: AccountLinkRecord, account: AccountRecord) throws {
        try database.write { db in
            guard let saved = try DurableRegistryCore.link(link.id, in: db), saved.phase == "installing",
                  DurableRegistryCore.sameLinkIntent(saved, link), saved.selfID == account.selfID,
                  link.accountID == account.id, link.principalID == account.principalID,
                  link.generation == account.credentialGeneration
            else { throw ServiceFailure.operationConflict }
            let current = try DurableRegistryCore.account(account.id, in: db)
            if link.targetAccountID != nil {
                guard let current, !current.isRemoving,
                      current.authenticationState == nil || current.authenticationState == "required",
                      current.credentialGeneration == link.previousGeneration,
                      current.selfID == account.selfID else { throw ServiceFailure.revisionConflict }
            } else {
                guard current == nil else { throw ServiceFailure.operationConflict }
            }
            try Self.validateLinkAdmission(link, in: db)
            try Self.save(account, in: db)
            var committed = link
            committed.phase = "committed"
            try DurableRegistryCore.saveLink(committed, in: db)
        }
    }
}
