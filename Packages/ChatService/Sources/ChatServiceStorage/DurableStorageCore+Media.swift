import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

enum MediaTable {
    case message, member, conversation

    fileprivate var kind: Int {
        switch self {
        case .message: KIBBLE_MEDIA_TABLE_MESSAGE
        case .member: KIBBLE_MEDIA_TABLE_MEMBER
        case .conversation: KIBBLE_MEDIA_TABLE_CONVERSATION
        }
    }
}

enum MediaPurge {
    case orphans, messageHistory, scopedMessageHistory([Conversation.ID]), conversation(Conversation.ID)
    case retainPins(Conversation.ID, [Message.ID]), overflow
}

extension DurableStorageCore {
    static func mediaRow(_ table: MediaTable, id: String, in db: Database) throws -> Row? {
        let statement = try mediaQuery(table, mode: KIBBLE_MEDIA_QUERY_ROW, in: db)
        return try Row.fetchOne(statement, arguments: [id])
    }

    static func mediaOriginIDs(_ table: MediaTable, in db: Database) throws -> some Cursor<String> {
        let statement = try mediaQuery(table, mode: KIBBLE_MEDIA_QUERY_IDS, in: db)
        return try String.fetchCursor(statement)
    }

    static func visibleMedia(_ key: Data, at date: Date, in db: Database) throws -> [Row] {
        let statement = try mediaQuery(.message, mode: KIBBLE_MEDIA_QUERY_VISIBLE, in: db)
        return try Row.fetchAll(statement, arguments: [date.timeIntervalSince1970, key])
    }

    static func containsMediaOrigin(_ table: MediaTable, id: String, in db: Database) throws -> Bool {
        let connection = try connection(db)
        let result = Data(id.utf8).withStorageBytes {
            kibble_storage_has_media_origin(connection, UInt32(table.kind), $0)
        }
        try check(result.status)
        return result.value
    }

    static func isCurrentMedia(
        _ source: IssuedMediaSource, key: Data, at date: Date, in db: Database
    ) throws -> Bool {
        let bytes = StorageText()
        defer { withExtendedLifetime(bytes) {} }
        let result = try kibble_storage_current_media(
            connection(db), bytes.bytes(key), mediaOrigin(source.origin, bytes: bytes),
            bytes.bytes(source.version), date.timeIntervalSince1970
        )
        try check(result.status)
        return result.value
    }

    static func replaceMedia(
        _ sources: [ProviderMediaSource], facts: MediaIndexFacts, in db: Database
    ) throws {
        let bytes = StorageText()
        defer { withExtendedLifetime(bytes) {} }
        let input = KibbleMediaFacts(
            origin: mediaOrigin(facts.origin, bytes: bytes), canonical: facts.canonical,
            created_at: facts.createdAt, expiry: facts.expiry, touched_at: facts.touchedAt
        )
        let candidates = try sources.map { source in
            let scheme: String? = if case let .remoteImage(url) = source { url.scheme ?? "" } else { nil }
            return try KibbleMediaCandidate(
                key: bytes.bytes(ServiceCodec.encode(source.selector)),
                value: bytes.bytes(SQLiteAccountStorage.encodeMediaSource(source)),
                new_version: bytes.bytes(UUID().uuidString), remote_image_scheme: bytes.optional(scheme)
            )
        }
        let connection = try connection(db)
        try candidates.withUnsafeBufferPointer { candidates in
            try check(kibble_storage_replace_media(
                connection, input, candidates.baseAddress, candidates.count
            ))
        }
    }

    static func removeMessageMedia(_ id: String, pinned: Bool = false, in db: Database) throws {
        let connection = try connection(db)
        let status = Data(id.utf8).withStorageBytes {
            kibble_storage_remove_message_media(connection, $0, pinned)
        }
        try check(status)
    }

    static func purgeMedia(_ removal: MediaPurge, in db: Database) throws {
        switch removal {
        case .orphans:
            try purgeMedia(KIBBLE_MEDIA_PRUNE_ORPHANS, in: db)
        case .messageHistory:
            try purgeMedia(KIBBLE_MEDIA_CLEAR_MESSAGES, in: db)
        case let .scopedMessageHistory(ids):
            try purgeMedia(KIBBLE_MEDIA_CLEAR_SCOPED_MESSAGES, ids: ids.map(\.rawValue), in: db)
        case let .conversation(id):
            try purgeMedia(KIBBLE_MEDIA_REMOVE_CONVERSATION, conversation: id.rawValue, in: db)
        case let .retainPins(id, messages):
            try purgeMedia(
                KIBBLE_MEDIA_RETAIN_PINS, conversation: id.rawValue, ids: messages.map(\.rawValue), in: db
            )
        case .overflow:
            try purgeMedia(KIBBLE_MEDIA_TRIM, in: db)
        }
    }

    private static func purgeMedia(
        _ kind: Int, conversation: String = "", ids: [String] = [], in db: Database
    ) throws {
        let connection = try connection(db)
        let bytes = StorageText()
        defer { withExtendedLifetime(bytes) {} }
        let scope = bytes.bytes(conversation)
        try ids.map { bytes.bytes($0) }.withUnsafeBufferPointer { ids in
            try check(kibble_storage_purge_media(connection, UInt32(kind), scope, ids.baseAddress, ids.count))
        }
    }

    private static func mediaQuery(_ table: MediaTable, mode: Int, in db: Database) throws -> Statement {
        guard let sql = kibble_storage_media_sql(UInt32(table.kind), UInt32(mode))
        else { throw ServiceFailure.internalFailure }
        return try db.cachedStatement(sql: String(cString: sql))
    }

    private static func mediaOrigin(_ origin: IssuedMediaOrigin, bytes: StorageText) -> KibbleMediaOrigin {
        func encode(_ kind: Int, _ id: String, conversation: String = "") -> KibbleMediaOrigin {
            KibbleMediaOrigin(
                kind: UInt32(kind), id: bytes.bytes(id), conversation: bytes.bytes(conversation)
            )
        }
        switch origin {
        case let .message(conversation, id):
            return encode(KIBBLE_MEDIA_MESSAGE, id.rawValue, conversation: conversation.rawValue)
        case let .pinnedMessage(conversation, id):
            return encode(KIBBLE_MEDIA_PIN, id.rawValue, conversation: conversation.rawValue)
        case let .member(id): return encode(KIBBLE_MEDIA_MEMBER, id.rawValue)
        case let .conversation(id):
            return encode(KIBBLE_MEDIA_CONVERSATION, id.rawValue, conversation: id.rawValue)
        }
    }
}
