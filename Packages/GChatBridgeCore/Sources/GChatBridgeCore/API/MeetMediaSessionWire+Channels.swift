import Foundation
internal import KibbleCoreFFI

public extension MeetMediaSessionWire {
    enum ActivityChannel: String, CaseIterable, Sendable {
        case reactions
        case messages = "meet_messages"
        case captions = "captions_v2"
    }

    enum ChannelCompression: Sendable, Equatable {
        case none
        case gzip
    }

    enum StreamControlFailure: String, Error, Sendable, Equatable {
        case configuration = "malformed server configuration"
        case channelList = "invalid server channel list"
        case descriptor = "malformed dcrpc descriptor"
        case ambiguous = "multiple dcrpc descriptors"
        case missingIdentifier = "missing assigned SCTP identifier"
        case identifier = "invalid assigned SCTP identifier"
        case ordering = "invalid ordered flag"
        case reliability = "invalid channel reliability flag"
        case reliabilityEncoding = "invalid channel reliability encoding"
        case reliabilityLimit = "channel reliability limit outside supported range"
        case compression = "unsupported channel compression"
    }

    struct StreamControlChannel: Sendable, Equatable {
        public let id: UInt16
        public let ordered: Bool
        public let maxPacketLifeTime: UInt16?
        public let maxRetransmits: UInt16?
        public let compression: ChannelCompression
    }

    /// Server config12 assigns SCTP streams. The native converter uses these
    /// IDs with negotiated=true; creating another channel with the label alone
    /// does not bind that channel to the assigned application stream.
    static func streamControlChannel(serverConfiguration data: Data) throws -> StreamControlChannel? {
        let result = MeetDataBridge.read(data, kibble_meet_media_control)
        try checkChannelFailure(result.failure)
        return channel(result.channel)
    }

    static func requestingActivityChannels(in configuration: Data, allowsGzipCaptions: Bool = false) -> Data {
        var offered = configuration
        withUnsafeMutablePointer(to: &offered) {
            kibble_meet_media_activity_offers(allowsGzipCaptions, $0, MeetDataBridge.append)
        }
        return offered
    }

    /// An unusable optional assignment withholds that activity alone.
    static func activityChannels(serverConfiguration data: Data, allowsGzipCaptions: Bool = false) throws
        -> [ActivityChannel: StreamControlChannel] {
        let result = MeetDataBridge.read(data) { kibble_meet_media_activities($0, allowsGzipCaptions) }
        try checkChannelFailure(result.failure)
        return [
            .reactions: channel(result.reactions),
            .messages: channel(result.messages),
            .captions: channel(result.captions)
        ].compactMapValues { $0 }
    }

    private static func channel(_ raw: KibbleMeetMediaChannel) -> StreamControlChannel? {
        guard raw.present else { return nil }
        return StreamControlChannel(
            id: raw.id, ordered: raw.ordered,
            maxPacketLifeTime: Int(raw.reliability) == KIBBLE_MEET_MEDIA_PACKET_LIFETIME ? raw.limit : nil,
            maxRetransmits: Int(raw.reliability) == KIBBLE_MEET_MEDIA_RETRANSMITS ? raw.limit : nil,
            compression: raw.gzip ? .gzip : .none
        )
    }

    private static func checkChannelFailure(_ failure: UInt8) throws {
        if failure != 0 {
            throw channelFailures[Int(failure)] ?? StreamControlFailure.configuration
        }
    }

    private static let channelFailures: [Int: StreamControlFailure] = [
        KIBBLE_MEET_MEDIA_CONFIGURATION: .configuration,
        KIBBLE_MEET_MEDIA_CHANNEL_LIST: .channelList,
        KIBBLE_MEET_MEDIA_DESCRIPTOR: .descriptor,
        KIBBLE_MEET_MEDIA_AMBIGUOUS: .ambiguous,
        KIBBLE_MEET_MEDIA_MISSING_IDENTIFIER: .missingIdentifier,
        KIBBLE_MEET_MEDIA_IDENTIFIER: .identifier,
        KIBBLE_MEET_MEDIA_ORDERING: .ordering,
        KIBBLE_MEET_MEDIA_RELIABILITY: .reliability,
        KIBBLE_MEET_MEDIA_RELIABILITY_ENCODING: .reliabilityEncoding,
        KIBBLE_MEET_MEDIA_RELIABILITY_LIMIT: .reliabilityLimit,
        KIBBLE_MEET_MEDIA_COMPRESSION: .compression
    ]
}
