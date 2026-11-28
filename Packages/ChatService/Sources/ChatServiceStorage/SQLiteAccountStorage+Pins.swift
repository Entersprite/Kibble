import ChatKit
import ChatService
import GRDB

extension SQLiteAccountStorage: ServiceMessagePinStorage {
    public func cachedMessagePins(in conversation: Conversation.ID) throws -> PinnedMessages? {
        try database.read { db in try DurableStorageCore.pins(in: conversation, db: db) }
    }
}
