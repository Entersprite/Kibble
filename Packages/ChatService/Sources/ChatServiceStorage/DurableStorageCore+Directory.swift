import ChatAPI
import ChatKit
import ChatPersistence
import ChatRules
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func applyConversationProjection(_ write: StoreWrite, in db: Database) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        switch write {
        case let .replaceConversations(conversations):
            let ids = conversations.map { strings.bytes($0.id.rawValue) }
            try ids.withUnsafeBufferPointer { ids in
                try check(kibble_storage_retain_conversations(connection, ids.baseAddress, ids.count))
            }
            for conversation in conversations {
                try writeConversation(
                    conversation, mode: KIBBLE_CONVERSATION_SNAPSHOT, connection: connection
                )
            }
        case let .upsertConversation(conversation):
            try writeConversation(conversation, mode: KIBBLE_CONVERSATION_SNAPSHOT, connection: connection)
        case let .classifyConversation(conversation):
            try writeConversation(conversation, mode: KIBBLE_CONVERSATION_CLASSIFY, connection: connection)
        case let .restoreConversation(conversation):
            try writeConversation(conversation, mode: KIBBLE_CONVERSATION_RESTORE, connection: connection)
        case let .setMembership(conversation, members):
            let id = strings.bytes(conversation.rawValue)
            try members.map { strings.bytes($0.rawValue) }.withUnsafeBufferPointer { members in
                try check(kibble_storage_replace_membership(
                    connection, id, members.baseAddress, members.count, equivalentStorageIDs
                ))
            }
        case let .removeConversation(id, before):
            try check(kibble_storage_remove_conversation(
                connection, strings.bytes(id.rawValue), KibbleStorageOptionalTime(before)
            ))
        case let .setConversationUnreadMark(id, at):
            try check(kibble_storage_set_conversation_unread_mark(
                connection, strings.bytes(id.rawValue), KibbleStorageOptionalTime(at)
            ))
        case let .setConversationNotificationSettings(id, level, muted, until):
            let level = try level.map(Wire.string)
            try check(kibble_storage_set_conversation_notifications(
                connection, strings.bytes(id.rawValue), strings.optional(level),
                muted ?? false, muted != nil, KibbleStorageOptionalTime(until)
            ))
        default:
            throw ServiceFailure.internalFailure
        }
    }

    private static func writeConversation(
        _ conversation: Conversation, mode: Int, connection: OpaquePointer
    ) throws {
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        let snapshot = try KibbleConversationSnapshot(
            id: strings.bytes(conversation.id.rawValue), kind: strings.bytes(Wire.string(conversation.kind)),
            title: strings.optional(conversation.title),
            avatar: strings.optional(conversation.avatarURL?.absoluteString),
            last_activity: KibbleStorageOptionalTime(conversation.lastActivity),
            mute_until: KibbleStorageOptionalTime(conversation.notificationMuteUntil),
            notification_level: strings.bytes(Wire.string(conversation.notificationLevel)),
            last_read: KibbleStorageOptionalTime(conversation.readPosition),
            marked_unread: KibbleStorageOptionalTime(conversation.markedUnreadAt),
            cleared_before: KibbleStorageOptionalTime(conversation.historyClearedBefore),
            latest_root: KibbleStorageOptionalTime(conversation.latestMainMessageAt),
            meeting: strings.optional(conversation.meeting.map(Wire.json)),
            unread_count: Int64(conversation.unreadCount), member_count: Int64(conversation.memberCount ?? 0),
            has_member_count: conversation.memberCount != nil, has_unread: conversation.hasUnread,
            muted: conversation.isMuted, threaded: conversation.isThreaded,
            replies_enabled: conversation.repliesEnabled, has_unread_thread: conversation.hasUnreadThread
        )
        try conversation.members.map { strings.bytes($0.rawValue) }.withUnsafeBufferPointer { members in
            try check(kibble_storage_write_conversation(
                connection, snapshot, UInt8(mode), members.baseAddress, members.count, equivalentStorageIDs
            ))
        }
    }

    static func applyMemberProjection(_ write: StoreWrite, in db: Database) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        switch write {
        case let .upsertMembers(members):
            for member in members {
                try upsertMember(member, connection: connection)
            }
        case let .setPresence(member, presence, until):
            try check(kibble_storage_set_member_claim(
                connection, strings.bytes(member.rawValue), UInt8(KIBBLE_MEMBER_PRESENCE),
                strings.optional(Wire.string(presence)), KibbleStorageOptionalTime(until)
            ))
        case let .setStatus(member, status):
            try check(kibble_storage_set_member_claim(
                connection, strings.bytes(member.rawValue), UInt8(KIBBLE_MEMBER_STATUS),
                strings.optional(status.map(Wire.json)), KibbleStorageOptionalTime(nil)
            ))
        case let .setCalendar(member, calendar):
            try check(kibble_storage_set_member_claim(
                connection, strings.bytes(member.rawValue), UInt8(KIBBLE_MEMBER_CALENDAR),
                strings.optional(calendar.map(Wire.json)), KibbleStorageOptionalTime(nil)
            ))
        default:
            throw ServiceFailure.internalFailure
        }
    }

    private static func upsertMember(_ member: Member, connection: OpaquePointer) throws {
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        let snapshot = try KibbleMemberSnapshot(
            id: strings.bytes(member.id.rawValue), kind: strings.bytes(Wire.string(member.kind)),
            name: strings.optional(member.displayName), email: strings.optional(member.email),
            avatar: strings.optional(member.avatarURL?.absoluteString),
            presence: strings.optional(member.presence.map(Wire.string)),
            dnd_until: KibbleStorageOptionalTime(member.doNotDisturbUntil),
            status: strings.optional(member.status.map(Wire.json)),
            calendar: strings.optional(member.calendar.map(Wire.json))
        )
        try check(kibble_storage_upsert_member(connection, snapshot))
    }
}

private extension KibbleStorageOptionalTime {
    init(_ date: Date?) {
        self.init(value: date?.timeIntervalSince1970 ?? 0, present: date != nil)
    }
}
