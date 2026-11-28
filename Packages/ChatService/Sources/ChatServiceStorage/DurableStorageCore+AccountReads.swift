import ChatAPI
import ChatKit
import ChatPersistence
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func snapshot(in db: Database, includingHistory: Set<Conversation.ID>) throws -> [ChatEvent] {
        let facts = try ProjectionSnapshotFacts(
            members: members(in: db), conversations: conversations(in: db),
            connection: connectionState(in: db), resources: resourceStatuses(in: db), me: localMember(in: db)
        )
        return try ChatStore.projectionSnapshot(facts, includingHistory: includingHistory) { id in
            try pins(in: id, db: db)
        } recentHistory: { id in
            try recentHistory(in: id, limit: 200, db: db)
        }
    }

    static func pins(in conversation: Conversation.ID, db: Database) throws -> PinnedMessages? {
        let (statement, arguments) = try query(KIBBLE_QUERY_PINS, id: conversation.rawValue, in: db)
        return try String.fetchOne(statement, arguments: arguments).map {
            try Wire.value(PinnedMessages.self, from: $0)
        }
    }

    static func localMember(in db: Database) throws -> Member.ID? {
        let (statement, arguments) = try query(KIBBLE_QUERY_LOCAL_MEMBER, in: db)
        return try String.fetchOne(statement, arguments: arguments).map { Member.ID($0) }
    }

    static func members(in db: Database) throws -> [Member] {
        try readRows(KIBBLE_QUERY_MEMBERS, in: db).map(ChatStore.decodeProjectedMember)
    }

    static func notificationMembers(_ ids: Set<Member.ID>, in db: Database) throws -> [Member] {
        guard !ids.isEmpty else { return [] }
        let capacity = Int(KIBBLE_QUERY_NOTIFICATION_MEMBER_LIMIT)
        guard ids.count <= capacity else { throw ServiceFailure.internalFailure }
        let (statement, _) = try query(KIBBLE_QUERY_NOTIFICATION_MEMBERS, in: db)
        var arguments: [(any DatabaseValueConvertible)?] = ids.map(\.rawValue)
        arguments += Array(repeating: nil, count: capacity - ids.count)
        return try Row.fetchAll(statement, arguments: StatementArguments(arguments))
            .map(ChatStore.decodeProjectedMember)
    }

    static func callHistory(_ query: CallHistoryQuery, in db: Database) throws -> CallHistoryPage {
        let before = try CallHistoryPosition.decode(for: query)
        let conversation = query.conversationID?.rawValue
        let plan = conversation.map { Data($0.utf8) }.withOptionalStorageBytes { scope in
            before.map { Data($0.messageID.utf8) }.withOptionalStorageBytes { messageID in
                kibble_storage_call_history_plan(KibbleProjectionCallHistory(
                    conversation: scope, before: messageID,
                    before_time: before?.time ?? 0, limit: Int64(query.limit)
                ))
            }
        }
        guard let sql = plan.sql else { throw CallHistoryError.invalidQuery }
        let statement = try db.cachedStatement(sql: String(cString: sql))
        let arguments: StatementArguments = [conversation, before?.time, before?.messageID, plan.limit]
        return try ChatStore.decodeProjectedCallHistory(statement, arguments: arguments, query: query)
    }

    private static func connectionState(in db: Database) throws -> ConnectionState {
        let (statement, arguments) = try query(KIBBLE_QUERY_CONNECTION_STATE, in: db)
        guard let value = try String.fetchOne(statement, arguments: arguments) else { return .idle }
        return try Wire.value(ConnectionState.self, from: value)
    }

    private static func resourceStatuses(in db: Database) throws -> [ResourceSyncStatus] {
        let (statement, arguments) = try query(KIBBLE_QUERY_RESOURCE_STATUSES, in: db)
        return try String.fetchAll(statement, arguments: arguments).map {
            try Wire.value(ResourceSyncStatus.self, from: $0)
        }
    }
}
