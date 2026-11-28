import ChatAPI
import ChatKit
import Foundation
internal import KibbleServiceFFI

enum ServiceRequestDecoding {
    static func decode(_ bytes: Data) throws -> ServiceRequest {
        let fields = bytes.withUnsafeBytes { buffer in
            kibble_service_inspect_request(buffer.bindMemory(to: UInt8.self).baseAddress, buffer.count)
        }
        if fields.matched, let request = try? decode(fields, from: bytes) {
            return request
        }
        // Preserve the full coding path and error order for exceptional requests.
        return try ServiceCodec.decode(ServiceRequest.self, from: bytes)
    }

    private static func decode(_ fields: KibbleServiceRequest, from bytes: Data) throws -> ServiceRequest {
        let deadline: Date? = if fields.deadline.end == 0 {
            nil
        } else {
            try ServiceCodec.decode(Date.self, from: bytes.subdata(in: range(fields.deadline, in: bytes)))
        }
        let header = try ServiceRequestHeader(
            requestID: ServiceRequestID(text(fields.request_id, in: bytes)),
            accountID: textIfPresent(fields.account_id, in: bytes).map { ConnectedAccountID($0) },
            accountRevision: textIfPresent(fields.account_revision, in: bytes).map { revision in
                ServiceAccountRevision(revision)
            },
            deadline: deadline,
            version: ServiceAPIVersion(major: UInt(fields.major), minor: UInt(fields.minor))
        )
        let payload = try ServiceCodec.decode(
            JSONValue.self, from: bytes.subdata(in: range(fields.payload, in: bytes))
        )
        return try ServiceRequest(
            header: header,
            operation: text(fields.operation, in: bytes),
            payload: payload
        )
    }

    private static func textIfPresent(_ field: KibbleServiceRequestField, in bytes: Data) throws -> String? {
        guard field.end != 0 else { return nil }
        return try text(field, in: bytes)
    }

    private static func text(_ field: KibbleServiceRequestField, in bytes: Data) throws -> String {
        let literal = range(field, in: bytes)
        if field.escaped {
            return try ServiceCodec.decode(String.self, from: bytes.subdata(in: literal))
        }
        return String(decoding: bytes[(literal.lowerBound + 1)..<(literal.upperBound - 1)], as: UTF8.self)
    }

    private static func range(_ field: KibbleServiceRequestField, in bytes: Data) -> Range<Int> {
        (bytes.startIndex + field.start)..<(bytes.startIndex + field.end)
    }
}
