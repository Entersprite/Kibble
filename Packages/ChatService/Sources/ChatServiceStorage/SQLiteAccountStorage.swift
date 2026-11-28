import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

public final class SQLiteAccountStorage: ServiceAccountStorage, Sendable {
    let account: ConnectedAccountID
    let database: DatabaseQueue
    let retention: Int
    let limits: AccountRetentionLimits
    let retentionClock: @Sendable () -> Date

    public init(
        account: ConnectedAccountID, path: String, retention: Int = 4096,
        limits: AccountRetentionLimits = AccountRetentionLimits(),
        retentionClock: @escaping @Sendable () -> Date = { Date() }
    ) throws {
        self.limits = limits; self.retentionClock = retentionClock
        self.account = account
        self.retention = max(1, retention)
        database = try DatabaseQueue(path: path)
        let stream = UUID().uuidString
        try database.write { db in
            if try DurableStorageCore.initializeAccount(proposedStream: stream, in: db) {
                try Self.rebuildMediaCatalog(db)
            }
            // A crash after dispatch is ambiguous. Never automatically dispatch it again.
            try DurableStorageCore.recover(in: db)
        }
        try database.write { db in try pruneRetention(db) }
        try database.write { db in try DurableStorageCore.applyProjectionState(.clearEphemeralState, in: db) }
    }

    public func checkpoint() throws -> ServiceCursor {
        try database.read { db in try checkpoint(db) }
    }

    public func recentHistory(in conversation: Conversation.ID, limit: Int) throws -> [Message] {
        try database.read { db in
            try DurableStorageCore.recentHistory(in: conversation, limit: limit, db: db)
        }
    }

    public func conversations() throws -> [Conversation] {
        try database.read { db in try DurableStorageCore.conversations(in: db) }
    }

    public func conversation(_ id: Conversation.ID) throws -> Conversation? {
        try database.read { db in try DurableStorageCore.conversation(id, in: db) }
    }

    /// Whatever the history confidence of the row: which conversation holds a
    /// message never changes.
    public func conversationID(containing message: Message.ID) throws -> Conversation.ID? {
        try database.read { db in try DurableStorageCore.messageLocation(message, in: db) }
    }

    public func append(_ event: ChatEvent, live: Bool) throws -> ServiceCursor {
        let bytes = try ServiceCodec.encode(event)
        guard bytes.count <= 2 * 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
        return try database.write { db in
            let known: Bool = if case let .messageReceived(message) = event {
                try DurableStorageCore.message(message.id, in: db) != nil
            } else {
                false
            }
            let reduction = ServiceReducer.reduce(event)
            try Self.applyCanonicalProjection(reduction.writes, in: db)
            try Self.updateMediaCatalog(event, db: db)
            try Self.appendNotifications(reduction.effects, live: live, known: known, db: db)
            try appendJournal(bytes, live: live, in: db)
            try pruneRetention(db)
            return try checkpoint(db)
        }
    }

    func appendJournal(_ event: Data, live: Bool, in db: Database) throws {
        try DurableStorageCore.appendJournal(
            event, live: live, retention: (retention, limits.maximumAge),
            now: retentionClock().timeIntervalSince1970, in: db
        )
    }

    public func readEvents(after cursor: ServiceCursor?, limit: Int) throws -> ServiceEventPage {
        try readEvents(after: cursor, limit: limit, includingHistory: [])
    }

    public func readEvents(
        after cursor: ServiceCursor?, limit: Int, includingHistory: Set<Conversation.ID>
    ) throws -> ServiceEventPage {
        try database.read { db in
            let snapshot = try DurableStorageCore.snapshot(in: db, includingHistory: includingHistory)
            let end = try checkpoint(db)
            return try DurableStorageCore.readJournal(
                after: cursor, end: end, snapshot: snapshot, limit: limit, in: db
            )
        }
    }

    func checkpoint(_ db: Database) throws -> ServiceCursor {
        try DurableStorageCore.accountCheckpoint(account: account, in: db)
    }
}
