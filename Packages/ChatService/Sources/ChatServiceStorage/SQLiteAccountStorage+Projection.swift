import ChatAPI
import ChatRules
import GRDB

extension SQLiteAccountStorage {
    static func applyCanonicalProjection(_ writes: [StoreWrite], in db: Database) throws {
        // Reducer order matters within a batch. Client replicas use their
        // own Swift writer and never call this account projection.
        for write in writes {
            switch write {
            case .upsertMessage, .upsertMessageKeepingReactions, .markMessageDeleted, .setReactions,
                 .invalidateMessagePins, .setReadState, .markUnread:
                try applyMessageProjection(write, in: db)
            case .setConnectionState, .setLocalMember, .setLastError, .setAvailability,
                 .setMeetingMetadataLoading, .setMentionBackfill, .setResourceSyncStatus,
                 .clearEphemeralState:
                try DurableStorageCore.applyProjectionState(write, in: db)
            case let .setMeetingMetadata(conversation, meeting):
                try DurableStorageCore.setMeetingMetadata(meeting, in: conversation, db: db)
            case .setScopedTyping, .setTyping, .clearActivityTyping, .setReadReceipts, .applyThreadChange,
                 .setUnreadThreads:
                try DurableStorageCore.applyActivity(write, in: db)
            case .invalidateReplicaHistory, .invalidateConversationHistory, .replaceMessagePins,
                 .reconcileThread:
                try DurableStorageCore.applyHistoryProjection(write, in: db)
            case .classifyConversation, .replaceConversations, .upsertConversation, .restoreConversation,
                 .setMembership, .removeConversation, .setConversationUnreadMark,
                 .setConversationNotificationSettings:
                try DurableStorageCore.applyConversationProjection(write, in: db)
            case .upsertMembers, .setPresence, .setStatus, .setCalendar:
                try DurableStorageCore.applyMemberProjection(write, in: db)
            case .insertMessageIfAbsent, .removeMessage, .beginMessageDelivery, .setMessageDelivery,
                 .interruptMessageDeliveries:
                throw ServiceFailure.internalFailure
            }
        }
    }

    private static func applyMessageProjection(_ write: StoreWrite, in db: Database) throws {
        switch write {
        case let .upsertMessage(message):
            try DurableStorageCore.upsertMessage(message, keepingReactions: false, in: db)
        case let .upsertMessageKeepingReactions(message):
            try DurableStorageCore.upsertMessage(message, keepingReactions: true, in: db)
        case let .markMessageDeleted(id, _):
            try DurableStorageCore.tombstoneMessage(id, in: db)
        case let .setReactions(message, reactions):
            try DurableStorageCore.setReactions(reactions, message: message, in: db)
        case let .invalidateMessagePins(conversation):
            try DurableStorageCore.invalidatePins(conversation, in: db)
        case let .setReadState(conversation, at, unread):
            try DurableStorageCore.setReadState(conversation, at: at, unread: unread, in: db)
        case let .markUnread(conversation, sender, at):
            try DurableStorageCore.markUnread(conversation, sender: sender, at: at, in: db)
        default:
            throw ServiceFailure.internalFailure
        }
    }
}
