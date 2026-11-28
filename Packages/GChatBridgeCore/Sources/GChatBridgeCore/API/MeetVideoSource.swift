import Foundation
internal import KibbleCoreFFI

/// One VP8 source and its optional retransmission source.
public struct MeetVideoSource: Sendable, Hashable {
    public let primary: UInt32
    public let retransmission: UInt32?

    public init(primary: UInt32, retransmission: UInt32? = nil) throws {
        guard primary > 0, retransmission != 0, retransmission != primary else {
            throw MeetCallWire.WireError.malformedResponse
        }
        self.primary = primary
        self.retransmission = retransmission
    }

    init(wire: KibbleMeetRTCVideoSource) throws {
        try self.init(
            primary: wire.primary,
            retransmission: wire.retransmission == 0 ? nil : wire.retransmission
        )
    }

    var wire: KibbleMeetRTCVideoSource {
        KibbleMeetRTCVideoSource(primary: primary, retransmission: retransmission ?? 0)
    }

    var protobuf: Data {
        var result = Data()
        withUnsafeMutablePointer(to: &result) { output in
            _ = kibble_meet_video_source_write(wire, output, MeetDataBridge.append)
        }
        return result
    }

    static func parse(_ data: Data) throws -> Self {
        try Self(wire: MeetDataBridge.read(data, kibble_meet_video_source_read))
    }
}
