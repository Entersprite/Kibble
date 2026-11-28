import Foundation
internal import KibbleCoreFFI

/// Copies Rust's synchronous borrowed views into the Swift adapter's values.
enum MeetDataBridge {
    static func read<T>(_ data: Data, _ read: (KibbleMeetSlice) -> T) -> T {
        data.withUnsafeBytes { (buffer: UnsafeRawBufferPointer) in
            read(KibbleMeetSlice(data: buffer.bindMemory(to: UInt8.self).baseAddress, len: buffer.count))
        }
    }

    static func text(_ view: KibbleMeetSlice) -> String? {
        view.data.map { String(decoding: UnsafeBufferPointer(start: $0, count: view.len), as: UTF8.self) }
    }

    static func value(_ scalar: KibbleMeetOptionalNumber) -> UInt64? {
        scalar.present ? scalar.value : nil
    }

    static let append: KibbleMeetAppend = { context, bytes, count in
        guard let context, let bytes else { return }
        context.assumingMemoryBound(to: Data.self).pointee.append(
            UnsafeBufferPointer(start: bytes, count: count)
        )
    }

    static func write(
        _ operation: Int, sequence: UInt64, option: Bool = false, first: String = "", second: String = ""
    ) throws -> Data {
        var result = Data()
        let status = withUnsafeMutablePointer(to: &result) { output in
            read(Data(first.utf8)) { first in
                read(Data(second.utf8)) { second in
                    kibble_meet_write_frame(UInt8(operation), sequence, option, first, second, output, append)
                }
            }
        }
        try check(status)
        return result
    }

    static func check(_ status: UInt8, rejection: (any Error)? = nil) throws {
        switch Int(status) {
        case KIBBLE_MEET_OK: return
        case KIBBLE_MEET_INVALID_IDENTIFIER: throw MeetCallWire.WireError.invalidIdentifier
        case KIBBLE_MEET_REJECTED: throw rejection ?? MeetCallWire.WireError.malformedResponse
        default: throw MeetCallWire.WireError.malformedResponse
        }
    }
}
