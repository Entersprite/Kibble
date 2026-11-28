import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB

extension SQLiteAccountStorage: ServiceMediaCatalog {
    public func mediaSources(for selector: MediaSelector, at date: Date) throws -> [IssuedMediaSource] {
        if case .unknown = selector {
            throw ServiceFailure.unsupportedOperation
        }
        let key = try ServiceCodec.encode(selector)
        guard key.count <= 32768 else { throw ServiceFailure.invalidRequest }
        return try database.read { db in
            let rows = try DurableStorageCore.visibleMedia(key, at: date, in: db)
            return try rows.map { row in
                try IssuedMediaSource(
                    origin: Self.mediaOrigin(row),
                    source: Self.decodeMediaSource(selector, from: row["value"]),
                    version: row["version"]
                )
            }
        }
    }

    public func isCurrentMediaSource(_ source: IssuedMediaSource, at date: Date) throws -> Bool {
        let key = try ServiceCodec.encode(source.source.selector)
        return try database.read { db in
            try DurableStorageCore.isCurrentMedia(source, key: key, at: date, in: db)
        }
    }

    public func rememberQueryMedia(_ messages: [Message], at date: Date) throws {
        try database.write { db in
            for message in messages where !message.isDeleted {
                guard try !DurableStorageCore.containsMediaOrigin(.message, id: message.id.rawValue, in: db)
                else { continue }
                let sources = ProviderMediaSource.collect(
                    attachments: message.attachments, reactions: message.reactions,
                    links: message.links, cards: message.cards, forwarded: message.content?.forwarded,
                    customEmoji: message.content?.customEmoji.map(\.emoji) ?? []
                )
                try Self.replaceMediaSources(
                    sources, facts: MediaIndexFacts(
                        origin: .message(message.conversationID, message.id),
                        canonical: false,
                        createdAt: message.createdAt.timeIntervalSince1970,
                        expiry: date.addingTimeInterval(900).timeIntervalSince1970,
                        touchedAt: date.timeIntervalSince1970
                    ), db: db
                )
            }
            try Self.trimMediaCatalog(db)
        }
    }

    public func rememberQueryConversations(_ conversations: [Conversation], at date: Date) throws {
        try database.write { db in
            for conversation in conversations {
                guard let url = conversation.avatarURL else { continue }
                try Self.replaceMediaSources(
                    [.remoteImage(url)], facts: MediaIndexFacts(
                        origin: .conversation(conversation.id), canonical: false, createdAt: 0,
                        expiry: date.addingTimeInterval(900).timeIntervalSince1970,
                        touchedAt: date.timeIntervalSince1970
                    ), db: db
                )
            }
            try Self.trimMediaCatalog(db)
        }
    }

    public func rememberQueryMembers(_ members: [Member], at date: Date) throws {
        try database.write { db in
            for member in members {
                var sources: [ProviderMediaSource] = member.avatarURL.map { [.remoteImage($0)] } ?? []
                if let emoji = member.status?.customEmoji,
                   emoji.imageToken?.isEmpty == false {
                    sources.append(.customEmoji(emoji))
                }
                guard !sources.isEmpty else { continue }
                let exists = try DurableStorageCore.containsMediaOrigin(
                    .member, id: member.id.rawValue, in: db
                )
                try Self.replaceMediaSources(
                    sources, facts: MediaIndexFacts(
                        origin: .member(member.id), canonical: exists, createdAt: 0,
                        expiry: date.addingTimeInterval(900).timeIntervalSince1970,
                        touchedAt: date.timeIntervalSince1970
                    ), db: db
                )
            }
            try Self.trimMediaCatalog(db)
        }
    }

    static func decodeMediaSource(_ selector: MediaSelector, from data: Data) throws -> ProviderMediaSource {
        switch selector {
        case .attachment: try .attachment(ServiceCodec.decode(Attachment.self, from: data))
        case .customEmoji: try .customEmoji(ServiceCodec.decode(CustomEmojiRef.self, from: data))
        case .remoteImage: try .remoteImage(ServiceCodec.decode(URL.self, from: data))
        case .unknown: throw ServiceFailure.unsupportedOperation
        }
    }
}
