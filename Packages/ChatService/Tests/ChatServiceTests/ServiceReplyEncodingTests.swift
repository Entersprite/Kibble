import ChatAPI
import Foundation
import Testing
@testable import ChatService

struct ServiceReplyEncodingTests {
    @Test(arguments: [
        ServiceResult.success(.object(["values": .array([.number(1.23), .null, .bool(false)])])),
        .failure(ServiceFailure(code: "fixtureDenied", details: .object(["reason": .string("fixture")]))),
        .unknown(type: "pending", payload: .object(["type": .string("outdated"), "extension": .number(1)]))
    ])
    func writesTheOriginalSwiftReplyBytes(_ result: ServiceResult) throws {
        let controls = String(String.UnicodeScalarView((0...31).compactMap(Unicode.Scalar.init)))
        let request = ServiceRequest(
            header: ServiceRequestHeader(
                requestID: ServiceRequestID(controls + "\\\"/e\u{301}\u{2028}\u{2029}🙂"),
                accountID: ConnectedAccountID(""),
                accountRevision: ServiceAccountRevision("rev/é"),
                deadline: Date(timeIntervalSince1970: 1_700_000_000),
                version: ServiceAPIVersion(major: UInt.max, minor: 0)
            ),
            operation: "synthetic",
            payload: .null
        )
        let response = ServiceResponse(replyingTo: request, result: result)
        let actual = try ServiceReplyEncoding.encode(replyingTo: request, result: result)
        #expect(try actual == ServiceCodec.encode(response))
    }

    @Test func preservesTheOriginalCodingPathWhenTheResultCannotBeEncoded() {
        let request = ServiceRequest(
            header: ServiceRequestHeader(requestID: ServiceRequestID("fixture")),
            operation: "synthetic",
            payload: .null
        )
        #expect(throws: EncodingError.self) {
            do {
                _ = try ServiceReplyEncoding.encode(replyingTo: request, result: .success(.number(.infinity)))
            } catch let EncodingError.invalidValue(value, context) {
                #expect(context.codingPath.map(\.stringValue) == ["result", "value"])
                throw EncodingError.invalidValue(value, context)
            }
        }
    }
}
