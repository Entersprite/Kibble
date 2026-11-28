import ChatKit
import ChatRules
import Foundation
import GRDB

public struct ProjectionSnapshotFacts: Sendable {
    let members: [Member]
    let conversations: [Conversation]
    let connection: ConnectionState
    let resources: [ResourceSyncStatus]
    let me: Member.ID?

    public init(
        members: [Member], conversations: [Conversation], connection: ConnectionState,
        resources: [ResourceSyncStatus], me: Member.ID?
    ) {
        self.members = members
        self.conversations = conversations
        self.connection = connection
        self.resources = resources
        self.me = me
    }
}

public extension ChatStore {
    /// Snapshot and an owner's checkpoint are read under one SQLite snapshot.
    /// Histories stay lazy; callers invalidate their previous history coverage.
    func readSnapshot<Value>(
        includingHistory: Set<Conversation.ID> = [],
        _ body: @Sendable (Database, [ChatEvent]) throws -> Value
    ) throws -> Value {
        try database.read { db in
            let facts = try ProjectionSnapshotFacts(
                members: Self.fetchMembers(db), conversations: Self.fetchStoredConversations(db),
                connection: Self.fetchConnectionState(db), resources: Self.fetchResourceSyncStatuses(db),
                me: Self.fetchMe(db)
            )
            let events = try Self.projectionSnapshot(facts, includingHistory: includingHistory) { id in
                try Self.fetchMessagePins(db, in: id)
            } recentHistory: { id in
                try Self.fetchRecentHistory(id, limit: 200, db: db)
            }
            return try body(db, events)
        }
    }

    /// Assembles typed facts that the caller read within its account transaction.
    static func projectionSnapshot(
        _ facts: ProjectionSnapshotFacts, includingHistory: Set<Conversation.ID>,
        cachedPins: (Conversation.ID) throws -> PinnedMessages?,
        recentHistory: (Conversation.ID) throws -> [Message]
    ) throws -> [ChatEvent] {
        var events: [ChatEvent] = [
            .conversationsChanged(facts.conversations),
            .membersResolved(facts.members),
            .connectionStateChanged(facts.connection)
        ]
        events += facts.resources.map(ChatEvent.resourceSyncChanged)
        if let me = facts.me, let member = facts.members.first(where: { $0.id == me }) {
            events.append(.selfIdentified(member))
        }
        var budget = 2 * 1024 * 1024
        try Self.appendPinSnapshots(
            to: &events, budget: &budget, preferred: includingHistory, cachedPins: cachedPins
        )
        let visibleIDs = Set(facts.conversations.map(\.id))
        for id in includingHistory.intersection(visibleIDs).sorted(by: { $0.rawValue < $1.rawValue }) {
            let history = try ChatEvent.historyLoaded(MessageHistoryUpdate(
                messages: recentHistory(id), conversationID: id
            ))
            let size = try Wire.json(history).utf8.count
            if size <= budget {
                events.append(history)
                budget -= size
            }
        }
        return events
    }
}
