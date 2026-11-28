import ChatKit
import GRDB

extension SQLiteAccountStorage {
    /// A delayed recovery body cannot overwrite a newer canonical server edit.
    /// Client optimistic edits live in separate replicas and do not enter this comparison.
    static func canonicalProviderEvents(_ events: [ChatEvent], in db: Database) throws -> [ChatEvent] {
        var messages: [Message.ID: Message] = [:]
        var lookedUp = Set<Message.ID>()
        var result: [ChatEvent] = []
        for event in events {
            switch event {
            case let .messageReceived(message), let .messageUpdated(message):
                if lookedUp.insert(message.id)
                    .inserted {
                    messages[message.id] = try DurableStorageCore.message(message.id, in: db)
                }
                if let current = messages[message.id], !DurableStorageCore.accepts(message, after: current) {
                    continue
                }
                messages[message.id] = message
            default: break
            }
            result.append(event)
        }
        return result
    }
}
