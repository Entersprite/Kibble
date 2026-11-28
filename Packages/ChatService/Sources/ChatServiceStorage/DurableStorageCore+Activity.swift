import ChatAPI
import ChatKit
import ChatRules
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func applyActivity(_ write: StoreWrite, in db: Database) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        switch write {
        case let .setScopedTyping(update):
            let input = KibbleScopedTyping(
                conversation: strings.bytes(update.conversationID.rawValue),
                thread: strings.bytes(update.threadID?.rawValue ?? ""),
                member: strings.bytes(update.member.rawValue), version: update.version ?? 0,
                has_version: update.version != nil, typing: update.isTyping
            )
            try check(kibble_storage_set_scoped_typing(connection, input))
        case let .setTyping(conversation, member, typing):
            try check(kibble_storage_set_typing(
                connection, strings.bytes(conversation.rawValue), strings.bytes(member.rawValue), typing
            ))
        case .clearActivityTyping:
            try check(kibble_storage_clear_typing(connection))
        case let .setReadReceipts(update):
            try setReadReceipts(update, connection: connection, strings: strings)
        case let .applyThreadChange(thread, conversation, change):
            try applyThreadChange(change, thread: thread, conversation: conversation, connection: connection)
        case let .setUnreadThreads(conversation, unread):
            try check(kibble_storage_set_unread_threads(
                connection, strings.bytes(conversation.rawValue), unread
            ))
        default:
            throw ServiceFailure.internalFailure
        }
    }

    private static func setReadReceipts(
        _ update: ReadReceiptUpdate, connection: OpaquePointer, strings: StorageText
    ) throws {
        let positions = update.positions.map { position in
            let micros = (position.readThrough.timeIntervalSince1970 * 1_000_000).rounded()
            let stored = Int64(exactly: micros)
            return KibbleReceiptPosition(
                member: strings.bytes(position.member.rawValue), micros: stored ?? 0,
                representable: stored != nil
            )
        }
        let conversation = strings.bytes(update.conversationID.rawValue)
        try positions.withUnsafeBufferPointer { positions in
            try check(kibble_storage_set_read_receipts(
                connection, conversation, update.enabled ?? false, update.enabled != nil,
                positions.baseAddress, positions.count
            ))
        }
    }

    private static func applyThreadChange(
        _ change: ThreadChange, thread: MessageThread.ID, conversation: Conversation.ID,
        connection: OpaquePointer
    ) throws {
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        var input = KibbleThreadChange()
        input.conversation = strings.bytes(conversation.rawValue)
        input.thread = strings.bytes(thread.rawValue)
        switch change {
        case let .counted(messages, unread):
            input.kind = UInt8(KIBBLE_THREAD_COUNTED)
            input.messages = Int64(messages)
            input.unread = Int64(unread ?? 0)
            input.has_value = unread != nil
        case let .read(upTo):
            input.kind = UInt8(KIBBLE_THREAD_READ)
            input.timestamp = upTo.timeIntervalSince1970
        case let .markedUnread(at):
            input.kind = UInt8(KIBBLE_THREAD_MARKED_UNREAD)
            input.timestamp = at?.timeIntervalSince1970 ?? 0
            input.has_value = at != nil
        case let .followed(followed):
            input.kind = UInt8(KIBBLE_THREAD_FOLLOWED)
            input.followed = followed
        case .unknown:
            return
        }
        try check(kibble_storage_apply_thread_change(connection, input))
    }
}
