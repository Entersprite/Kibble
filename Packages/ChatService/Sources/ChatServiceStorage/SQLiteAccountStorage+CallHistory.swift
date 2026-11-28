import ChatKit
import ChatService
import GRDB

extension SQLiteAccountStorage: ServiceCallHistoryStorage {
    public func callHistory(_ query: CallHistoryQuery) throws -> CallHistoryPage {
        try database.read { db in try DurableStorageCore.callHistory(query, in: db) }
    }
}
