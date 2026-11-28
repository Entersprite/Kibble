import ChatAPI
import ChatKit
import ChatService
import Foundation
import GRDB
internal import KibbleStorageFFI

extension DurableStorageCore {
    static func accountCheckpoint(account: ConnectedAccountID, in db: Database) throws -> ServiceCursor {
        let stream = StreamDecoder()
        defer { withExtendedLifetime(stream) {} }
        let checkpoint = try kibble_storage_account_checkpoint(
            connection(db), Unmanaged.passUnretained(stream).toOpaque(), readStream
        )
        try check(checkpoint.status)
        guard let id = stream.id else { throw ServiceFailure.internalFailure }
        return ServiceCursor(accountID: account, streamID: id, sequence: checkpoint.sequence)
    }

    static func readJournal(
        after cursor: ServiceCursor?, end: ServiceCursor, snapshot: [ChatEvent], limit: Int,
        in db: Database
    ) throws -> ServiceEventPage {
        let decoder = EventDecoder(end: end)
        defer { withExtendedLifetime(decoder) {} }
        let input = KibbleStorageJournalInput(
            cursor_matches: cursor?.accountID == end.accountID && cursor?.streamID == end.streamID,
            after: cursor?.sequence ?? 0, end: end.sequence, limit: Int64(limit)
        )
        let result = try kibble_storage_read_journal(
            connection(db), input, Unmanaged.passUnretained(decoder).toOpaque(), readEvent
        )
        try check(result.status, codecError: decoder.error)
        let checkpoint = if !result.replace, decoder.events.isEmpty, let cursor {
            cursor
        } else {
            decoder.cursor(at: result.delivered)
        }
        return ServiceEventPage(
            checkpoint: checkpoint,
            snapshot: result.replace ? snapshot : nil,
            events: decoder.events,
            hasMore: result.has_more
        )
    }
}

private final class StreamDecoder {
    var id: ServiceStreamID?
}

private func readStream(_ context: UnsafeMutableRawPointer?, _ bytes: KibbleStorageBytes) -> Bool {
    guard let context else { return false }
    let buffer = UnsafeBufferPointer(start: bytes.data, count: bytes.count)
    let decoder = Unmanaged<StreamDecoder>.fromOpaque(context).takeUnretainedValue()
    decoder.id = ServiceStreamID(String(decoding: buffer, as: UTF8.self))
    return true
}

private final class EventDecoder {
    let end: ServiceCursor
    var events: [ServiceEvent] = []
    var error: (any Error)?

    init(end: ServiceCursor) {
        self.end = end
    }

    func cursor(at sequence: UInt64) -> ServiceCursor {
        ServiceCursor(accountID: end.accountID, streamID: end.streamID, sequence: sequence)
    }
}

private func readEvent(
    _ context: UnsafeMutableRawPointer?, _ sequence: UInt64, _ bytes: KibbleStorageBytes
) -> Bool {
    guard let context else { return false }
    let decoder = Unmanaged<EventDecoder>.fromOpaque(context).takeUnretainedValue()
    do {
        let data = bytes.data.map { Data(bytes: $0, count: bytes.count) } ?? Data()
        try decoder.events.append(ServiceEvent(
            cursor: decoder.cursor(at: sequence), event: ServiceCodec.decode(ChatEvent.self, from: data),
            isLiveArrival: false
        ))
        return true
    } catch {
        decoder.error = error
        return false
    }
}
