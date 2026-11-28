import ChatAPI
import Foundation
import Testing
@testable import ChatService

struct ServiceRequestDecodingTests {
    @Test func aSlicedFrameHasTheSameIdentitiesDeadlineAndPayload() throws {
        let json = #"""
        {"header":{"version":{"major":1,"minor":18446744073709551615},
        "requestID":"\u00e9\uD83D\uDE42","accountID":"account","accountRevision":"rev",
        "deadline":"2099-01-01T00:00:00.123456Z"},"operation":"futureOp",
        "payload":{"values":[1.0, null, false, "quote: \""]}}
        """#
        var buffer = Data([0xfe, 0xfd, 0xfc])
        buffer.append(contentsOf: json.utf8)
        let frame = buffer[3...]
        let original = try ServiceCodec.decode(ServiceRequest.self, from: frame)
        #expect(frame.startIndex == 3)
        #expect(try ServiceRequestDecoding.decode(frame) == original)
    }

    @Test func exceptionalRequestFieldsPreserveTheOriginalCodingPath() throws {
        let bytes = Data(#"""
        {"header":{"version":{"major":1.0,"minor":0},"requestID":"request",
        "deadline":"impossible"},"operation":"listAccounts","payload":{}}
        """#.utf8)
        #expect(throws: DecodingError.self) {
            do {
                _ = try ServiceRequestDecoding.decode(bytes)
            } catch let DecodingError.dataCorrupted(context) {
                #expect(context.codingPath.map(\.stringValue) == ["header", "deadline"])
                throw DecodingError.dataCorrupted(context)
            }
        }
    }
}
