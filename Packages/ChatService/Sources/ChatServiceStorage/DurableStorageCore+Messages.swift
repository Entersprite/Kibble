import ChatKit
import ChatPersistence
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func upsertMessage(_ message: Message, keepingReactions: Bool, in db: Database) throws {
        let connection = try connection(db)
        let message = try keepingReactions ? ChatStore.messageKeepingReactions(message, in: db) : message
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        let identity = KibbleStorageMessageIdentity(
            id: strings.bytes(message.id.rawValue),
            conversation: strings.bytes(message.conversationID.rawValue),
            local_id: strings.optional(message.localID), created_at: message.createdAt.timeIntervalSince1970
        )
        let result = kibble_storage_prepare_message(connection, identity)
        if Int(result.code) == KIBBLE_STORAGE_CLEARED_HISTORY { return }
        try check(result)
        if let columns = try ChatStore.changedMessageColumns(message, in: db) {
            let row = storedMessage(message, identity: identity, columns: columns, strings: strings)
            try check(kibble_storage_persist_message(connection, row))
        } else {
            try check(kibble_storage_verify_message_history(connection, identity.id))
        }
        if keepingReactions, !message.isDeleted {
            try check(kibble_storage_advance_message_activity(connection, identity))
        }
    }

    static func tombstoneMessage(_ id: Message.ID, in db: Database) throws {
        let connection = try connection(db)
        try check(Data(id.rawValue.utf8).withStorageBytes {
            kibble_storage_tombstone_message(connection, $0)
        })
    }

    static func setReactions(_ reactions: [Reaction], message: Message.ID, in db: Database) throws {
        guard let changed = try ChatStore.changedReactionColumn(reactions, message: message, in: db)
        else { return }
        let connection = try connection(db)
        try check(Data(message.rawValue.utf8).withStorageBytes { id in
            Data(changed.utf8).withStorageBytes { kibble_storage_set_reactions(connection, id, $0) }
        })
    }

    static func invalidatePins(_ conversation: Conversation.ID, in db: Database) throws {
        let connection = try connection(db)
        try check(Data(conversation.rawValue.utf8).withStorageBytes {
            kibble_storage_invalidate_pins(connection, $0)
        })
    }

    static func setReadState(_ conversation: Conversation.ID, at: Date, unread: Int, in db: Database) throws {
        let connection = try connection(db)
        try check(Data(conversation.rawValue.utf8).withStorageBytes {
            kibble_storage_set_read_state(connection, $0, at.timeIntervalSince1970, Int64(unread))
        })
    }

    static func markUnread(
        _ conversation: Conversation.ID, sender: Member.ID, at: Date, in db: Database
    ) throws {
        let connection = try connection(db)
        try check(Data(conversation.rawValue.utf8).withStorageBytes { conversation in
            Data(sender.rawValue.utf8).withStorageBytes { sender in
                kibble_storage_mark_unread(
                    connection, conversation, sender, at.timeIntervalSince1970, equivalentStorageIDs
                )
            }
        })
    }

    private static func storedMessage(
        _ message: Message, identity: KibbleStorageMessageIdentity,
        columns: MessageProjectionColumns, strings: StorageText
    ) -> KibbleStorageMessageRow {
        KibbleStorageMessageRow(
            identity: identity, thread: strings.bytes(message.threadID.rawValue),
            sender: strings.bytes(message.sender.rawValue), text: strings.bytes(message.text),
            reactions: strings.bytes(columns.reactions), attachments: strings.bytes(columns.attachments),
            mentions: strings.bytes(columns.mentions), links: strings.bytes(columns.links),
            cards: strings.bytes(columns.cards), call_status: strings.optional(columns.callStatus),
            call_metadata: strings.optional(columns.callMetadata),
            content: strings.optional(columns.content), activity: strings.optional(columns.activity),
            edited_at: message.editedAt?.timeIntervalSince1970 ?? 0,
            has_edit: message.editedAt != nil, deleted: message.isDeleted, reply: message.isReply
        )
    }
}

/// Keeps the encoded columns alive until SQLite finalizes its statements.
final class StorageText {
    private var buffers: [NSData] = []

    func bytes(_ value: String) -> KibbleStorageBytes {
        bytes(Data(value.utf8))
    }

    func bytes(_ value: Data) -> KibbleStorageBytes {
        let buffer = value as NSData
        buffers.append(buffer)
        return buffer.storageBytes
    }

    func optional(_ value: String?) -> KibbleStorageOptionalBytes {
        guard let value else { return KibbleStorageOptionalBytes() }
        return KibbleStorageOptionalBytes(bytes: bytes(value), present: true)
    }
}
