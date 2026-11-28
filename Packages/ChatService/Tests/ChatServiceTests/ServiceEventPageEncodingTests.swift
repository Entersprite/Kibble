import ChatAPI
import ChatKit
import Foundation
import Testing
@testable import ChatService

struct ServiceEventPageEncodingTests {
    @Test func replayLiveAndReplacementPagesMatchTheOriginalSwiftBytes() throws {
        let account = ConnectedAccountID("e\u{301}/🙂\u{1d}")
        let stream = ServiceStreamID("fixture/\\\"")
        let cursor = ServiceCursor(accountID: account, streamID: stream, sequence: .max)
        let previous = ServiceCursor(accountID: account, streamID: stream, sequence: .max - 1)
        let future = ChatEvent.unknown(type: "fixtureFuture", payload: .object([
            "value": .array([.number(1.25), .null, .string("variant")]),
            "extension": .bool(false)
        ]))
        let replay = ServiceEvent(cursor: previous, event: future, isLiveArrival: false)
        let live = ServiceEvent(cursor: cursor, event: future, isLiveArrival: true)
        for page in [
            ServiceEventPage(checkpoint: cursor, snapshot: nil, events: [replay, live], hasMore: true),
            ServiceEventPage(checkpoint: cursor, snapshot: nil, events: [], hasMore: false),
            ServiceEventPage(checkpoint: cursor, snapshot: [], events: [], hasMore: false),
            ServiceEventPage(checkpoint: cursor, snapshot: [future], events: [], hasMore: false)
        ] {
            let encoded = try ServiceEventPageEncoding.encode(page)
            #expect(try encoded == ServiceCodec.encode(page))
        }
    }

    @Test func refusesAnOversizeFrame() {
        let cursor = ServiceCursor(
            accountID: ConnectedAccountID("account"), streamID: ServiceStreamID("stream"), sequence: 1
        )
        let text = String(repeating: "x", count: 4 * 1024 * 1024)
        let event = ChatEvent.unknown(type: "large", payload: .string(text))
        let page = ServiceEventPage(checkpoint: cursor, snapshot: [event], events: [], hasMore: false)
        #expect(throws: ServiceFailure.frameTooLarge) { try ServiceEventPageEncoding.encode(page) }
    }
}
