import ChatAPI
import ChatKit
import ChatRules
import ChatService
import Foundation
import GRDB

extension SQLiteAccountStorage: ServiceNotificationStorage {
    static func appendNotifications(_ effects: [SyncEffect], live: Bool, known: Bool, db: Database) throws {
        for effect in effects {
            switch effect {
            case let .announceArrival(message) where live && !known && !message.isDeleted:
                try DurableStorageCore.appendNotification(
                    message.conversationID, message: message.id, position: nil, in: db
                )
            case let .withdrawAnnouncements(conversation, position):
                try DurableStorageCore.appendNotification(
                    conversation, message: nil, position: position, in: db
                )
            default: break
            }
        }
    }

    public func initializeNotifications(for device: ServiceDeviceID) throws {
        try database.write { db in try DurableStorageCore.initializeNotifications(for: device, in: db) }
    }

    public func notifications(for device: ServiceDeviceID) throws -> ServiceNotificationPage {
        try database.read { db in try DurableStorageCore.notifications(for: device, in: db) }
    }

    public func acknowledgeNotifications(for device: ServiceDeviceID, through sequence: Int64) throws {
        try database.write { db in
            try DurableStorageCore.acknowledgeNotifications(for: device, through: sequence, in: db)
        }
    }

    public func notificationFacts(_ id: Message.ID) throws -> ServiceNotificationFacts? {
        try database.read { db in
            guard let message = try DurableStorageCore.message(id, in: db), !message.isDeleted,
                  let conversation = try DurableStorageCore.conversation(message.conversationID, in: db)
            else { return nil }
            let thread = message.isReply ? try DurableStorageCore.notificationThread(
                message.threadID, in: message.conversationID, db: db
            ) : nil
            let read = message.isReply ? thread?.readPosition : conversation.readPosition
            if let read, read >= message.createdAt { return nil }
            let me = try DurableStorageCore.localMember(in: db)
            let ids = Set(conversation.members.prefix(14))
                .union([message.sender]).union(me.map { [$0] } ?? [])
            return try ServiceNotificationFacts(
                message: message, conversation: conversation,
                members: DurableStorageCore.notificationMembers(ids, in: db),
                me: me, thread: thread
            )
        }
    }
}
