import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum ServiceEventPageEncoding {
    static func encode(_ page: ServiceEventPage) throws -> Data {
        if let payloads = try? encodePayloads(page),
           let encoded = try assemble(page, bodies: payloads.bodies, snapshot: payloads.snapshot) {
            return encoded
        }
        // Retain the Swift codec's diagnostics and handling of very deep payloads.
        let encoded = try ServiceCodec.encode(page)
        guard encoded.count <= 4 * 1024 * 1024 else { throw ServiceFailure.frameTooLarge }
        return encoded
    }

    private static func encodePayloads(_ page: ServiceEventPage) throws -> (bodies: Data, snapshot: Data?) {
        (try ServiceCodec.encode(page.events.map(\.event)), try page.snapshot.map(ServiceCodec.encode))
    }

    private static func assemble(_ page: ServiceEventPage, bodies: Data, snapshot: Data?) throws -> Data? {
        let cursors = EventCursorBuffers()
        let encodedBodies = bodies as NSData
        let encodedSnapshot = snapshot.map { $0 as NSData }
        defer { withExtendedLifetime((cursors, encodedBodies, encodedSnapshot)) {} }

        let checkpoint = cursors.borrow(page.checkpoint)
        let facts = page.events.map { event in
            KibbleServiceEventFacts(cursor: cursors.borrow(event.cursor), live: event.isLiveArrival)
        }
        var output = Data(capacity: min(bodies.count, 4 * 1024 * 1024))
        let status = facts.withUnsafeBufferPointer { events in
            var input = KibbleServiceEventPage(
                checkpoint: checkpoint, bodies: borrowServiceWireBytes(encodedBodies),
                snapshot: borrowServiceWireBytes(encodedSnapshot), events: events.baseAddress,
                count: events.count, has_more: page.hasMore
            )
            return withUnsafeMutablePointer(to: &output) {
                kibble_service_write_event_page(&input, $0, appendServiceWireBytes)
            }
        }
        if Int(status) == KIBBLE_EVENT_PAGE_FRAME_TOO_LARGE {
            throw ServiceFailure.frameTooLarge
        }
        return Int(status) == KIBBLE_EVENT_PAGE_OK ? output : nil
    }
}

private final class EventCursorBuffers {
    private var identifiers: [NSData] = []

    func borrow(_ cursor: ServiceCursor) -> KibbleServiceCursorFacts {
        KibbleServiceCursorFacts(
            account_id: borrow(cursor.accountID.rawValue), stream_id: borrow(cursor.streamID.rawValue),
            sequence: cursor.sequence
        )
    }

    private func borrow(_ value: String) -> KibbleServiceBytes {
        let data = Data(value.utf8) as NSData
        identifiers.append(data)
        return borrowServiceWireBytes(data)
    }
}
