import ChatAPI
import ChatKit
import ChatPersistence
import ChatRules
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func applyProjectionState(_ write: StoreWrite, in db: Database) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        let state = try projectionState(write, strings: strings)
        try check(kibble_storage_write_projection_state(connection, state))
    }

    private static func projectionState(
        _ write: StoreWrite, strings: StorageText
    ) throws -> KibbleProjectionState {
        switch write {
        case let .setConnectionState(state):
            try storedState(KIBBLE_PROJECTION_CONNECTION, value: Wire.json(state), strings: strings)
        case let .setLocalMember(member):
            storedState(KIBBLE_PROJECTION_LOCAL_MEMBER, value: member.rawValue, strings: strings)
        case let .setLastError(error):
            try storedState(KIBBLE_PROJECTION_LAST_ERROR, value: error.map(Wire.json), strings: strings)
        case let .setAvailability(availability):
            try storedState(KIBBLE_PROJECTION_AVAILABILITY, value: Wire.json(availability), strings: strings)
        case let .setMeetingMetadataLoading(loading):
            storedState(KIBBLE_PROJECTION_MEETING_LOADING, flag: loading, strings: strings)
        case let .setMentionBackfill(status):
            storedState(
                KIBBLE_PROJECTION_MENTION_BACKFILL, count: Int64(status.failedConversations),
                flag: status.running, strings: strings
            )
        case let .setResourceSyncStatus(status):
            try storedState(
                KIBBLE_PROJECTION_RESOURCE_SYNC,
                key: Wire.json([status.resource.rawValue, status.conversationID?.rawValue]),
                value: status.phase == .ready ? nil : Wire.json(status), strings: strings
            )
        case .clearEphemeralState:
            try storedState(
                KIBBLE_PROJECTION_CLEAR_EPHEMERAL, value: Wire.json(ConnectionState.idle), strings: strings
            )
        default:
            throw ServiceFailure.internalFailure
        }
    }

    private static func storedState(
        _ kind: Int, key: String = "", value: String? = nil, count: Int64 = 0, flag: Bool = false,
        strings: StorageText
    ) -> KibbleProjectionState {
        KibbleProjectionState(
            key: strings.bytes(key), value: strings.optional(value), count: count,
            kind: UInt8(kind), flag: flag
        )
    }

    static func setMeetingMetadata(
        _ meeting: MeetingOccurrence?, in conversation: Conversation.ID, db: Database
    ) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        let value = try meeting.map(Wire.json)
        let kind = try Wire.string(Conversation.Kind.meetChat)
        try check(kibble_storage_set_meeting_metadata(
            connection, strings.bytes(conversation.rawValue), strings.bytes(kind), strings.optional(value)
        ))
    }

    static func applyHistoryProjection(_ write: StoreWrite, in db: Database) throws {
        let connection = try connection(db)
        let strings = StorageText()
        defer { withExtendedLifetime(strings) {} }
        switch write {
        case .invalidateReplicaHistory:
            try check(kibble_storage_invalidate_replica_history(connection))
        case let .invalidateConversationHistory(conversations):
            try conversations.map { strings.bytes($0.rawValue) }.withUnsafeBufferPointer { ids in
                try check(kibble_storage_invalidate_conversation_history(
                    connection, ids.baseAddress, ids.count
                ))
            }
        case let .replaceMessagePins(conversation, pins):
            let value = try ChatStore.messagePinSnapshotColumn(pins, in: conversation)
            try check(kibble_storage_replace_pins(
                connection, strings.bytes(conversation.rawValue), strings.bytes(value)
            ))
        case let .reconcileThread(thread, conversation, keeping):
            try keeping.map { strings.bytes($0.rawValue) }.withUnsafeBufferPointer { ids in
                try check(kibble_storage_reconcile_thread(
                    connection, strings.bytes(conversation.rawValue), strings.bytes(thread.rawValue),
                    ids.baseAddress, ids.count
                ))
            }
        default:
            throw ServiceFailure.internalFailure
        }
    }
}
