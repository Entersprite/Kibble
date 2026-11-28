import ChatKit
import GRDB

public extension ChatStore {
    /// Decodes columns using the date and legacy JSON codecs shared with the replica.
    static func decodeProjectedConversation(
        _ row: Row, members: (String) -> [Member.ID]
    ) throws -> Conversation {
        let stored = try ConversationRow(row: row)
        return try stored.conversation(members: members(stored.id))
    }

    static func decodeProjectedMembership(_ row: Row) throws -> (conversation: String, member: Member.ID) {
        let membership = try MembershipRow(row: row)
        return (membership.conversationID, Member.ID(membership.memberID))
    }

    static func decodeProjectedMessage(_ row: Row) throws -> Message {
        try MessageRow(row: row).message
    }

    static func decodeProjectedMember(_ row: Row) throws -> Member {
        try MemberRow(row: row).member
    }

    static func decodeProjectedHistory(
        _ statement: Statement, arguments: StatementArguments
    ) throws -> [Message] {
        try MessageRow.fetchAll(statement, arguments: arguments).reversed().map { try $0.message }
    }
}
