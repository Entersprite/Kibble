import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

struct MediaIndexFacts {
    let origin: IssuedMediaOrigin
    let canonical: Bool
    let createdAt: Double
    let expiry: Double
    let touchedAt: Double
}

extension SQLiteAccountStorage {
    static func updateMediaCatalog(_ event: ChatEvent, db: Database) throws {
        switch event {
        case let .statusChanged(member, _): try indexProfileMedia(member.rawValue, member: true, db: db)
        case let .messageUpdated(message):
            try DurableStorageCore.removeMessageMedia(message.id.rawValue, pinned: true, in: db)
            try indexStoredMedia(message.id.rawValue, db: db)
        case let .messageReceived(message):
            try indexStoredMedia(message.id.rawValue, db: db)
        case let .historyLoaded(update):
            for id in Set(update.messages.map(\.id.rawValue)) {
                try indexStoredMedia(id, db: db)
            }
        case let .messageDeleted(id, _):
            try DurableStorageCore.removeMessageMedia(id.rawValue, pinned: true, in: db)
            try indexStoredMedia(id.rawValue, db: db)
        case let .reactionChanged(id, _): try indexStoredMedia(id.rawValue, db: db)
        default: try updateProfileMedia(event, db: db)
        }
        try trimMediaCatalog(db)
    }

    private static func updateProfileMedia(_ event: ChatEvent, db: Database) throws {
        switch event {
        case let .membersResolved(members), let .membersChanged(_, members):
            for member in members {
                try indexProfileMedia(member.id.rawValue, member: true, db: db)
            }
        case let .selfIdentified(member): try indexProfileMedia(member.id.rawValue, member: true, db: db)
        case let .conversationUpdated(row), let .conversationClassified(row): try indexProfileMedia(
                row.id.rawValue,
                member: false,
                db: db
            )
        case let .conversationsChanged(rows):
            try DurableStorageCore.purgeMedia(.orphans, in: db)
            for row in rows {
                try indexProfileMedia(row.id.rawValue, member: false, db: db)
            }
        case .historyInvalidated:
            try DurableStorageCore.purgeMedia(.messageHistory, in: db)
        case let .conversationHistoryInvalidated(ids) where !ids.isEmpty:
            try DurableStorageCore.purgeMedia(.scopedMessageHistory(ids), in: db)
        case let .conversationRemoved(id, _):
            try DurableStorageCore.purgeMedia(.conversation(id), in: db)
        default: return
        }
    }

    static func indexStoredMedia(_ id: String, db: Database) throws {
        guard let row = try DurableStorageCore.mediaRow(.message, id: id, in: db) else {
            try DurableStorageCore.removeMessageMedia(id, in: db)
            return
        }
        let contentJSON: String? = row["content"]
        let content = try contentJSON
            .map { try ServiceCodec.decode(MessageContent.self, from: Data($0.utf8)) }
        let sources = try ProviderMediaSource.collect(
            attachments: decodeMediaColumn([Attachment].self, row: row, key: "attachments"),
            reactions: decodeMediaColumn([Reaction].self, row: row, key: "reactions"),
            links: decodeMediaColumn([MessageLink].self, row: row, key: "links"),
            cards: decodeMediaColumn([AppCard].self, row: row, key: "cards"),
            forwarded: content?.forwarded, customEmoji: content?.customEmoji.map(\.emoji) ?? []
        )
        try replaceMediaSources(
            sources,
            facts: MediaIndexFacts(
                origin: .message(.init(row["conversationID"]), .init(id)), canonical: true,
                createdAt: row["createdAt"], expiry: 253_402_300_799,
                touchedAt: Date().timeIntervalSince1970
            ), db: db
        )
    }

    static func indexProfileMedia(_ id: String, member: Bool, db: Database) throws {
        let row = try DurableStorageCore.mediaRow(member ? .member : .conversation, id: id, in: db)
        let url = (row?["avatarURL"] as String?).flatMap(URL.init(string:))
        var sources: [ProviderMediaSource] = url.map { [.remoteImage($0)] } ?? []
        if member, let json = row?["status"] as String?,
           let status = try? ServiceCodec.decode(MemberStatus.self, from: Data(json.utf8)),
           let emoji = status.customEmoji, emoji.imageToken?.isEmpty == false {
            sources.append(.customEmoji(emoji))
        }
        try replaceMediaSources(
            sources,
            facts: MediaIndexFacts(
                origin: member ? .member(.init(id)) : .conversation(.init(id)), canonical: true,
                createdAt: 0, expiry: 253_402_300_799,
                touchedAt: Date().timeIntervalSince1970
            ), db: db
        )
    }

    static func replaceMediaSources(
        _ sources: [ProviderMediaSource], facts: MediaIndexFacts, db: Database
    ) throws {
        var unique: [MediaSelector: ProviderMediaSource] = [:]
        for source in sources {
            unique[source.selector] = source
        }
        try DurableStorageCore.replaceMedia(Array(unique.values), facts: facts, in: db)
    }

    static func encodeMediaSource(_ source: ProviderMediaSource) throws -> Data {
        switch source {
        case let .attachment(value): try ServiceCodec.encode(value)
        case let .customEmoji(value): try ServiceCodec.encode(value)
        case let .remoteImage(value): try ServiceCodec.encode(value)
        }
    }

    static func mediaOrigin(_ row: Row) throws -> IssuedMediaOrigin {
        switch row["originKind"] as String {
        case "message": .message(.init(row["conversationID"]), .init(row["originID"]))
        case "pinMessage": .pinnedMessage(.init(row["conversationID"]), .init(row["originID"]))
        case "member": .member(.init(row["originID"]))
        case "conversation": .conversation(.init(row["originID"]))
        default: throw ServiceFailure.invalidResponse
        }
    }

    static func decodeMediaColumn<T: Decodable>(_ type: T.Type, row: Row, key: String) throws -> T {
        let json: String = row[key]
        return try ServiceCodec.decode(type, from: Data(json.utf8))
    }
}
