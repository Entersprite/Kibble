import ChatAPI
import Foundation
internal import KibbleServiceFFI

enum ServiceReplyEncoding {
    static func encode(replyingTo request: ServiceRequest, result: ServiceResult) throws -> Data {
        if let (kind, value) = try? encodeValue(result),
           let reply = assemble(request.header, kind: kind, value: value) {
            return reply
        }
        // Keep the public codec's coding paths when an associated value fails to encode.
        return try ServiceCodec.encode(ServiceResponse(replyingTo: request, result: result))
    }

    private static func encodeValue(_ result: ServiceResult) throws -> (Int, Data) {
        switch result {
        case let .success(value): (KIBBLE_REPLY_SUCCESS, try ServiceCodec.encode(value))
        case let .failure(value): (KIBBLE_REPLY_FAILURE, try ServiceCodec.encode(value))
        case .unknown: (KIBBLE_REPLY_OPAQUE, try ServiceCodec.encode(result))
        }
    }

    private static func assemble(_ header: ServiceRequestHeader, kind: Int, value: Data) -> Data? {
        let requestID = Data(header.requestID.rawValue.utf8) as NSData
        let accountID = header.accountID.map { Data($0.rawValue.utf8) as NSData }
        let revision = header.accountRevision.map { Data($0.rawValue.utf8) as NSData }
        let encoded = value as NSData
        defer { withExtendedLifetime((requestID, accountID, revision, encoded)) {} }

        var reply = KibbleServiceReply(
            request_id: borrowServiceWireBytes(requestID), account_id: borrowServiceWireBytes(accountID),
            account_revision: borrowServiceWireBytes(revision), value: borrowServiceWireBytes(encoded),
            major: UInt64(header.version.major), minor: UInt64(header.version.minor),
            has_account: accountID != nil, has_revision: revision != nil, kind: UInt8(kind)
        )
        var output = Data(capacity: value.count)
        let written = withUnsafeMutablePointer(to: &output) {
            kibble_service_write_reply(&reply, $0, appendServiceWireBytes)
        }
        return written ? output : nil
    }
}
