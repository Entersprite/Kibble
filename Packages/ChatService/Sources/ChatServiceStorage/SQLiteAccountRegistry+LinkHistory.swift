import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

public extension SQLiteAccountRegistry {
    func pruneLinkHistory() throws -> [AccountLinkID] {
        try database.write { db in
            try DurableRegistryCore.pruneLinks(limits: linkRetention, now: retentionClock(), in: db)
        }
    }

    func admitNewLinkOperation(_ id: ServiceOperationID, principal: ServicePrincipalID) throws {
        try database.write { db in
            try DurableRegistryCore.admitLink(
                id, principal: principal, limits: linkRetention, now: retentionClock(), in: db
            )
        }
    }
}
