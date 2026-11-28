import Foundation
internal import KibbleCoreFFI

/// One top-level field, described by number rather than by name.
public struct ProtoField: Sendable, Hashable {
    /// The field number off the wire. **Not** a generated case name: the proto
    /// this repo vendors is stale, and a number is the only thing that stays
    /// true across a regeneration.
    public let number: Int

    /// 0 varint, 1 fixed64, 2 length-delimited, 5 fixed32.
    public let wireType: Int

    /// Payload size in bytes, excluding the tag - and, for a length-delimited
    /// field (wire type 2), excluding its length-prefix varint too.
    public let byteCount: Int

    public init(number: Int, wireType: Int, byteCount: Int) {
        self.number = number
        self.wireType = wireType
        self.byteCount = byteCount
    }
}

/// A schema-independent walk over top-level protobuf fields.
public enum ProtoFieldScan {
    /// A partial result contains every readable field before the first failure.
    public static func fields(in data: Data) -> (fields: [ProtoField], truncated: Bool) {
        var fields: [ProtoField] = []
        let complete = scanFields(in: data) { field, _ in
            fields.append(ProtoField(
                number: Int(field.number),
                wireType: Int(field.wire_type),
                byteCount: field.end - field.payload_start
            ))
            return true
        }
        return (fields, !complete)
    }

    /// Removes one scalar for an addressed update while retaining every other
    /// encoded field, including fields unknown to the current provider.
    static func removingVarint(_ number: Int, from data: Data) -> Data? {
        guard let target = UInt64(exactly: number) else { return nil }
        var result = Data()
        var removed = false
        let complete = scanFields(in: data) { field, start in
            if field.number == target {
                guard field.wire_type == 0, !removed else { return false }
                removed = true
            } else {
                result.append(data[start ..< start + field.end])
            }
            return true
        }
        return complete ? result : nil
    }

    /// Returns readable length-delimited payloads for the requested field in wire order.
    public static func payloads(ofField number: Int, in data: Data) -> [Data] {
        var results: [Data] = []
        _ = scanFields(in: data) { field, start in
            if Int(field.number) == number, field.wire_type == 2 {
                results.append(data[(start + field.payload_start) ..< (start + field.end)])
            }
            return true
        }
        return results
    }

    /// Returns readable varints for the requested field in wire order.
    ///
    /// Do not log arbitrary values: varints can contain identifiers or timestamps.
    public static func varintValues(ofField number: Int, in data: Data) -> [UInt64] {
        var results: [UInt64] = []
        _ = scanFields(in: data) { field, _ in
            if Int(field.number) == number, field.wire_type == 0 {
                results.append(field.varint)
            }
            return true
        }
        return results
    }

    static func packedVarintValues(in data: Data, limit: Int) -> [UInt64]? {
        data.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
            let bytes = bytes.bindMemory(to: UInt8.self)
            var values: [UInt64] = []
            var offset = 0
            while offset < bytes.count {
                guard values.count < limit else { return nil }
                let varint = kibble_proto_varint(
                    bytes.baseAddress?.advanced(by: offset),
                    bytes.count - offset
                )
                guard varint.end > 0 else { return nil }
                values.append(varint.value)
                offset += varint.end
            }
            return values
        }
    }

    private static func scanFields(in data: Data, _ visit: (KibbleProtoField, Data.Index) -> Bool) -> Bool {
        data.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
            let bytes = bytes.bindMemory(to: UInt8.self)
            var offset = 0
            while offset < bytes.count {
                let field = kibble_proto_field(bytes.baseAddress?.advanced(by: offset), bytes.count - offset)
                guard field.end > 0, visit(field, data.startIndex + offset) else { return false }
                offset += field.end
            }
            return true
        }
    }
}
