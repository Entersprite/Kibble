import ChatAPI
import ChatKit
import ChatRules
import ChatService
import Foundation
import GRDB

extension SQLiteAccountStorage: ServiceProviderCheckpointStorage {
    public func providerCheckpoint() throws -> Data? {
        try database.read { db in try DurableStorageCore.providerCheckpoint(in: db) }
    }

    public func appendProviderBatch(
        _ batch: ProviderEventBatch, canonicalEvents rawEvents: [ChatEvent]
    ) throws -> ServiceEventPage {
        try ProviderBatchBounds.validateCanonicalCount(rawEvents.count, for: batch)
        return try database.write { db in
            guard let prepared = try Self.prepareProviderBatch(batch, rawEvents: rawEvents, in: db) else {
                return try ServiceEventPage(
                    checkpoint: checkpoint(db),
                    snapshot: nil,
                    events: [],
                    hasMore: false
                )
            }
            let writes = prepared.items.flatMap(\.reduction.writes)
            try Self.applyCanonicalProjection(writes, in: db)
            return try commitProviderBatch(batch, prepared: prepared, in: db)
        }
    }

    private struct PreparedEvent {
        let event: ChatEvent
        let encoded: Data
        let reduction: Reduction
    }

    private struct PreparedBatch {
        let items: [PreparedEvent]
        let known: Set<Message.ID>
    }

    private static func prepareProviderBatch(
        _ batch: ProviderEventBatch, rawEvents: [ChatEvent], in db: Database
    ) throws -> PreparedBatch? {
        let events = try canonicalProviderEvents(rawEvents, in: db)
        let encoded = try events.map(ServiceCodec.encode)
        try ProviderBatchBounds.validateEncodedEvents(encoded)
        var known = Set<Message.ID>()
        for event in events {
            if case let .messageReceived(message) = event,
               try DurableStorageCore.message(message.id, in: db) != nil {
                known.insert(message.id)
            }
        }
        guard try DurableStorageCore.checkProviderBatch(batch, in: db) else { return nil }
        let items = zip(events, encoded).map { event, bytes in
            PreparedEvent(event: event, encoded: bytes, reduction: ServiceReducer.reduce(event))
        }
        return PreparedBatch(items: items, known: known)
    }

    private func commitProviderBatch(
        _ batch: ProviderEventBatch, prepared: PreparedBatch, in db: Database
    ) throws -> ServiceEventPage {
        var known = prepared.known
        var committed: [ServiceEvent] = []
        for item in prepared.items {
            let event = item.event
            let seen: Bool = if case let .messageReceived(message) = event {
                !known.insert(message.id).inserted
            } else {
                false
            }
            try Self.updateMediaCatalog(event, db: db)
            try Self.appendNotifications(item.reduction.effects, live: batch.isLive, known: seen, db: db)
            try appendJournal(item.encoded, live: batch.isLive, in: db)
            let cursor = try checkpoint(db)
            committed.append(ServiceEvent(cursor: cursor, event: event, isLiveArrival: batch.isLive))
        }
        try DurableStorageCore.commitProviderCheckpoint(batch, in: db)
        try pruneRetention(db)
        return try ServiceEventPage(
            checkpoint: checkpoint(db),
            snapshot: nil,
            events: committed,
            hasMore: false
        )
    }
}
