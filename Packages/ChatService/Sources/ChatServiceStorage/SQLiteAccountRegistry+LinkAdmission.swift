import ChatAPI
import ChatService
import Foundation
import GRDB

extension SQLiteAccountRegistry {
    public func removalRevision() throws -> String {
        try database.read { db in try String(DurableRegistryCore.removalRevision(in: db)) }
    }

    public func validateLinkAdmission(_ link: AccountLinkRecord) throws {
        try database.read { db in try Self.validateLinkAdmission(link, in: db) }
    }

    static func validateLinkAdmission(_ link: AccountLinkRecord, in db: Database) throws {
        guard let identity = link.selfID, let admitted = Int64(link.removalRevision ?? "0") else {
            throw ServiceFailure.invalidRequest
        }
        try DurableRegistryCore.validateLink(link.principalID, identity: identity, revision: admitted, in: db)
    }
}
