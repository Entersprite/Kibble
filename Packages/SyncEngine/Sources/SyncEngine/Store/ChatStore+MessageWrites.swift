import ChatKit
import ChatRules
import GRDB

package extension ChatStore {
    static func performMessageRemoval(_ write: StoreWrite, in db: Database) throws {
        switch write {
        case let .markMessageDeleted(id, _):
            // A tombstone, not a removal: the message keeps its place in the
            // ordering because the protocol keeps sending it and a hole would
            // break paging. A message the store never held is simply not here -
            // it holds pages, not all of history - so this is a no-op then.
            // Its mentions go with its text: a tombstone mentions nobody. And
            // its reactions: a tombstone offers no toggles. Its links and cards
            // go too: a tombstone points nowhere (links spec §5).
            try db.execute(
                sql: """
                UPDATE message SET isDeleted = 1, text = '', mentions = '[]', reactions = '[]',
                                   links = '[]', cards = '[]', callStatus = NULL,
                                   callMetadata = NULL, content = NULL, activity = NULL
                WHERE id = ? AND (isDeleted <> 1 OR text <> '' OR mentions <> '[]'
                    OR reactions <> '[]' OR links <> '[]' OR cards <> '[]' OR callStatus IS NOT NULL
                    OR callMetadata IS NOT NULL OR content IS NOT NULL OR activity IS NOT NULL)
                """,
                arguments: [id.rawValue]
            )
            try verifyMessageHistory(id.rawValue, in: db)
        case let .removeMessage(id):
            // Gone, not tombstoned: nothing was ever posted, so there is no
            // place in the ordering to keep.
            //
            // By id, never by `localID`. The server echoes the client's
            // `localID` back onto the delivered message, so a `localID` delete
            // would take the real row whenever the echo beat the failure -
            // which is exactly what a lost response to a POST that landed
            // looks like. A row that is already gone is a no-op, which is what
            // makes this safe in that case rather than merely lucky.
            try db.execute(
                sql: "DELETE FROM message WHERE id = ?",
                arguments: [id.rawValue]
            )
        default: break
        }
    }

    static func updateReactions(_ reactions: [Reaction], message: Message.ID, in db: Database) throws {
        if let changed = try changedReactionColumn(reactions, message: message, in: db) {
            try db.execute(
                sql: "UPDATE message SET reactions = ? WHERE id = ?",
                arguments: [changed, message.rawValue]
            )
        }
    }

    static func advanceConversationActivity(_ message: Message, in db: Database) throws {
        guard !message.isDeleted, try !isClearedHistory(message, in: db) else { return }
        let value = StoredDate.value(message.createdAt)
        try db.execute(
            sql: """
            UPDATE conversation SET lastActivity = ?
            WHERE id = ? AND (lastActivity IS NULL OR lastActivity < ?)
            """,
            arguments: [value, message.conversationID.rawValue, value]
        )
    }

    static func upsertUnclearedMessage(_ message: Message, in db: Database) throws {
        guard try !isClearedHistory(message, in: db) else { return }
        // An authoritative upsert retires this exact optimistic identity even
        // if an adapter's canonical ID happens to equal the client's row ID.
        // Client admission creates its pending entry after this write, atomically.
        try db.execute(
            sql: "DELETE FROM messageDelivery WHERE messageID = ?", arguments: [message.id.rawValue]
        )
        // An optimistic copy and its echo are the same message with two
        // different ids: the client invented one, the server assigned the
        // other. Keyed on `localID`, which the server echoes back and which
        // is `nil` on everyone else's messages - so this can never merge two
        // messages that merely both lack one.
        //
        // The `id <> ?` clause is what keeps an ordinary re-delivery of the
        // same server message from deleting the row it is about to write.
        if let localID = message.localID {
            try db.execute(
                sql: "DELETE FROM message WHERE localID = ? AND id <> ?",
                arguments: [localID, message.id.rawValue]
            )
        }
        if let incoming = try changedMessageRow(message, in: db) {
            try incoming.upsert(db)
        }
        try verifyMessageHistory(message.id.rawValue, in: db)
    }

    static func insertUnclearedMessageIfAbsent(_ message: Message, in db: Database) throws {
        guard try !isClearedHistory(message, in: db) else { return }
        try MessageRow(message).insert(db, onConflict: .ignore)
        if db.changesCount > 0 {
            try verifyMessageHistory(message.id.rawValue, in: db)
        }
    }

    static func setMentionBackfill(_ status: MentionBackfillStatus, in db: Database) throws {
        try db.execute(
            sql: """
            UPDATE syncState SET mentionBackfillRunning = ?, mentionBackfillFailed = ?
            WHERE id = 1 AND (mentionBackfillRunning <> ? OR mentionBackfillFailed <> ?)
            """,
            arguments: [
                status.running,
                status.failedConversations,
                status.running,
                status.failedConversations
            ]
        )
    }
}

public extension ChatStore {
    static func changedReactionColumn(
        _ reactions: [Reaction], message: Message.ID, in db: Database
    ) throws -> String? {
        let existing = try String.fetchOne(
            db, sql: "SELECT reactions FROM message WHERE id = ?", arguments: [message.rawValue]
        )
        guard let existing, try Wire.value([Reaction].self, from: existing) != reactions else { return nil }
        return try Wire.json(reactions)
    }

    /// Ordinary pushes preserve known reactions. A tombstone takes its own values.
    static func messageKeepingReactions(_ message: Message, in db: Database) throws -> Message {
        var kept = message
        if !message.isDeleted, let stored = try String.fetchOne(
            db, sql: "SELECT reactions FROM message WHERE id = ?", arguments: [message.id.rawValue]
        ) {
            kept.reactions = try Wire.value([Reaction].self, from: stored)
        }
        return kept
    }

    /// Encodes the existing row format after the caller has retired the echo.
    /// A nil result means the transaction should verify history without rewriting the row.
    static func changedMessageColumns(
        _ message: Message, in db: Database
    ) throws -> MessageProjectionColumns? {
        try changedMessageRow(message, in: db).map(MessageProjectionColumns.init)
    }

    private static func changedMessageRow(_ message: Message, in db: Database) throws -> MessageRow? {
        let incoming = try MessageRow(message)
        if let stored = try MessageRow.fetchOne(db, key: incoming.id) {
            // Alternate JSON key order can encode the same message.
            if incoming == stored { return nil }
            if try stored.message == message { return nil }
        }
        return incoming
    }
}

public struct MessageProjectionColumns: Sendable {
    public let reactions: String
    public let attachments: String
    public let mentions: String
    public let links: String
    public let cards: String
    public let callStatus: String?
    public let callMetadata: String?
    public let content: String?
    public let activity: String?

    fileprivate init(_ row: MessageRow) {
        reactions = row.reactions
        attachments = row.attachments
        mentions = row.mentions
        links = row.links
        cards = row.cards
        callStatus = row.callStatus
        callMetadata = row.callMetadata
        content = row.content
        activity = row.activity
    }
}
