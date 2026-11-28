import ChatKit
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func notificationThread(
        _ thread: MessageThread.ID, in conversation: Conversation.ID, db: Database
    ) throws -> MessageThread? {
        let connection = try connection(db)
        let repliers = ReplierDecoder()
        defer { withExtendedLifetime(repliers) {} }
        let summary = Data(conversation.rawValue.utf8).withStorageBytes { conversationID in
            Data(thread.rawValue.utf8).withStorageBytes { threadID in
                kibble_storage_notification_thread(
                    connection, conversationID, threadID,
                    Unmanaged.passUnretained(repliers).toOpaque(), readReplier
                )
            }
        }
        try check(summary.status)
        guard summary.has_thread else { return nil }
        return MessageThread(
            id: thread, conversationID: conversation, replyCount: Int(summary.reply_count),
            lastActivity: storedTime(summary.last_activity), isFollowed: summary.followed,
            readPosition: storedTime(summary.read_position),
            markedUnreadAt: storedTime(summary.marked_unread_at),
            unreadCount: summary.has_unread_count ? Int(summary.unread_count) : nil,
            recentRepliers: repliers.ids, hasUnread: summary.unread
        )
    }
}

private final class ReplierDecoder {
    var ids: [Member.ID] = []
}

private func readReplier(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let buffer = UnsafeBufferPointer(start: bytes.data, count: bytes.count)
    let decoder = Unmanaged<ReplierDecoder>.fromOpaque(context).takeUnretainedValue()
    decoder.ids.append(Member.ID(String(decoding: buffer, as: UTF8.self)))
    return true
}

private func storedTime(_ value: KibbleStorageOptionalTime) -> Date? {
    value.present ? Date(timeIntervalSince1970: value.value) : nil
}
