import ChatAPI
import ChatKit
import ChatPersistence
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func conversations(in db: Database) throws -> [Conversation] {
        let rows = try readRows(KIBBLE_QUERY_CONVERSATIONS, in: db)
        let membership = try readRows(KIBBLE_QUERY_MEMBERSHIP, in: db)
            .map(ChatStore.decodeProjectedMembership)
        let members = Dictionary(grouping: membership, by: \.conversation).mapValues { $0.map(\.member) }
        return try rows.map { row in
            try ChatStore.decodeProjectedConversation(row) { members[$0] ?? [] }
        }
    }

    static func conversation(_ id: Conversation.ID, in db: Database) throws -> Conversation? {
        guard let row = try readRows(KIBBLE_QUERY_CONVERSATION, id: id.rawValue, in: db).first
        else { return nil }
        let members = try readRows(KIBBLE_QUERY_MEMBERSHIP, id: id.rawValue, in: db)
            .map { try ChatStore.decodeProjectedMembership($0).member }
        return try ChatStore.decodeProjectedConversation(row) { _ in members }
    }

    static func message(_ id: Message.ID, in db: Database) throws -> Message? {
        try readRows(KIBBLE_QUERY_MESSAGE, id: id.rawValue, in: db)
            .first.map(ChatStore.decodeProjectedMessage)
    }

    static func messageLocation(_ id: Message.ID, in db: Database) throws -> Conversation.ID? {
        let (statement, arguments) = try query(KIBBLE_QUERY_MESSAGE_LOCATION, id: id.rawValue, in: db)
        return try String.fetchOne(statement, arguments: arguments).map { Conversation.ID($0) }
    }

    static func recentHistory(
        in conversation: Conversation.ID, limit: Int, db: Database
    ) throws -> [Message] {
        let (statement, arguments) = try query(
            KIBBLE_QUERY_RECENT_HISTORY, id: conversation.rawValue, limit: limit, in: db
        )
        return try ChatStore.decodeProjectedHistory(statement, arguments: arguments)
    }

    static func readRows(
        _ kind: Int, id: String? = nil, limit: Int = 0, in db: Database
    ) throws -> [Row] {
        let (statement, arguments) = try query(kind, id: id, limit: limit, in: db)
        return try Row.fetchAll(statement, arguments: arguments)
    }

    static func query(
        _ kind: Int, id: String? = nil, limit: Int = 0, in db: Database
    ) throws -> (Statement, StatementArguments) {
        let plan = id.map { Data($0.utf8) }.withOptionalStorageBytes { bytes in
            kibble_storage_projection_plan(KibbleProjectionQuery(
                kind: UInt32(kind), id: bytes, limit: Int64(limit)
            ))
        }
        guard let sql = plan.sql else { throw ServiceFailure.internalFailure }
        var arguments = StatementArguments()
        if let id { arguments += [id] }
        if plan.limit != 0 { arguments += [plan.limit] }
        return (try db.cachedStatement(sql: String(cString: sql)), arguments)
    }
}
