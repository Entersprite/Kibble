import Foundation
internal import KibbleCoreFFI

/// Camera and presentation stream controls on the current native session's dcrpc channel.
public enum MeetVideoStreamWire {
    public struct Context: Sendable, Equatable {
        let session: String
        let conference: String

        public init(mediaSession: String, conferenceID: String) throws {
            session = mediaSession
            conference = conferenceID
            try MeetDataBridge.check(withContext(kibble_meet_video_context))
        }

        fileprivate func withContext<T>(_ body: (KibbleMeetVideoContext) -> T) -> T {
            MeetDataBridge.read(Data(session.utf8)) { session in
                MeetDataBridge.read(Data(conference.utf8)) { conference in
                    body(KibbleMeetVideoContext(session: session, conference: conference))
                }
            }
        }

        func identity(direction: UInt64, stream: String) -> Data {
            var result = Data()
            withUnsafeMutablePointer(to: &result) { output in
                withContext { context in
                    MeetDataBridge.read(Data(stream.utf8)) { stream in
                        kibble_meet_video_identity(context, direction, stream, output, MeetDataBridge.append)
                    }
                }
            }
            return result
        }
    }

    public struct Downstream: Sendable, Equatable {
        public let source: MeetVideoSource
        public let muted: Bool
        public let isCamera: Bool
        /// Source-derived participant key: a MeetingDevice resource, when present.
        public let deviceName: String?

        let id: String
        let descriptor: Data
        let context: Context
    }

    public static func register(
        context: Context,
        source: MeetVideoSource,
        camera: Bool = true,
        requestID: UInt64,
        header: Data
    ) throws -> Data {
        try write(
            KIBBLE_MEET_VIDEO_REGISTER,
            context: context,
            source: source,
            enabled: camera,
            requestID: requestID,
            header: header
        )
    }

    public static func mute(context: Context, muted: Bool, requestID: UInt64, header: Data) throws -> Data {
        try write(
            KIBBLE_MEET_VIDEO_MUTE,
            context: context,
            enabled: muted,
            requestID: requestID,
            header: header
        )
    }

    public static func confirm(
        from data: Data,
        context: Context,
        source: MeetVideoSource? = nil,
        muted: Bool,
        camera: Bool? = nil,
        requestID: UInt64
    ) throws {
        let status = context.withContext { context in
            MeetDataBridge.read(data) { input in
                kibble_meet_video_confirm(
                    input, context, source?.wire ?? KibbleMeetRTCVideoSource(),
                    requestID, muted, camera != nil, camera ?? false
                )
            }
        }
        try MeetDataBridge.check(status)
    }

    public static func search(context: Context, requestID: UInt64, header: Data) throws -> Data {
        try write(KIBBLE_MEET_VIDEO_SEARCH, context: context, requestID: requestID, header: header)
    }

    public static func downstreams(
        from data: Data,
        context: Context,
        requestID: UInt64
    ) throws -> [Downstream] {
        var result = VideoRows(context: context)
        let status = withUnsafeMutablePointer(to: &result) { output in
            context.withContext { context in
                MeetDataBridge.read(data) { input in
                    kibble_meet_video_downstreams(input, context, requestID, output, collectVideo)
                }
            }
        }
        try MeetDataBridge.check(status)
        guard result.complete else { throw MeetCallWire.WireError.malformedResponse }
        return result.values
    }

    public static func preferred(_ streams: [Downstream]) -> Downstream? {
        let flags = Data(streams.map { ($0.muted ? 1 : 0) | ($0.isCamera ? 2 : 0) })
        let index = MeetDataBridge.read(flags, kibble_meet_video_preferred)
        return streams.indices.contains(index) ? streams[index] : nil
    }

    public static func view(
        context: Context,
        stream: Downstream,
        requestID: UInt64,
        header: Data,
        enabled: Bool = true
    ) throws -> Data {
        guard stream.context == context else { throw MeetCallWire.WireError.invalidIdentifier }
        return try write(
            KIBBLE_MEET_VIDEO_VIEW,
            context: context,
            descriptor: stream.descriptor,
            enabled: enabled,
            requestID: requestID,
            header: header
        )
    }

    public static func confirmView(
        from data: Data,
        context: Context,
        stream: Downstream,
        requestID: UInt64
    ) throws {
        guard stream.context == context else { throw MeetCallWire.WireError.invalidIdentifier }
        let status = context.withContext { context in
            MeetDataBridge.read(stream.descriptor) { descriptor in
                MeetDataBridge.read(data) { input in
                    kibble_meet_video_confirm_view(input, context, descriptor, requestID)
                }
            }
        }
        try MeetDataBridge.check(status)
    }

    private static func write(
        _ kind: Int, context: Context, source: MeetVideoSource? = nil, descriptor: Data = Data(),
        enabled: Bool = false, requestID: UInt64, header: Data
    ) throws -> Data {
        var result = Data()
        let status = withUnsafeMutablePointer(to: &result) { output in
            context.withContext { context in
                MeetDataBridge.read(descriptor) { descriptor in
                    MeetDataBridge.read(header) { header in
                        let command = KibbleMeetVideoCommand(
                            request: requestID, source: source?.wire ?? KibbleMeetRTCVideoSource(),
                            descriptor: descriptor, kind: UInt8(kind), enabled: enabled
                        )
                        return kibble_meet_video_write(
                            context,
                            command,
                            header,
                            output,
                            MeetDataBridge.append
                        )
                    }
                }
            }
        }
        try MeetDataBridge.check(status)
        return result
    }

    private struct VideoRows {
        let context: Context
        var values: [Downstream] = []
        var complete = true
    }

    private static let collectVideo: KibbleMeetVisitVideo = { output, value in
        guard let output, let row = value?.pointee else { return }
        let result = output.assumingMemoryBound(to: VideoRows.self)
        guard let id = MeetDataBridge.text(row.id), let descriptor = row.descriptor.data,
              let source = try? MeetVideoSource(wire: row.source) else {
            result.pointee.complete = false
            return
        }
        let stream = Downstream(
            source: source, muted: row.muted, isCamera: row.camera,
            deviceName: MeetDataBridge.text(row.device),
            id: id, descriptor: Data(bytes: descriptor, count: row.descriptor.len),
            context: result.pointee.context
        )
        result.pointee.values.append(stream)
    }
}

public extension MeetVideoStreamWire {
    struct DeviceAudio: Sendable, Equatable {
        public let deviceName: String
        public let muted: Bool?
        public var sourceSSRCs: [UInt32] = []
    }

    /// Addressed observations keep group microphones separate.
    static func deviceAudio(from data: Data, context: Context, requestID: UInt64) throws -> [DeviceAudio] {
        var result: [DeviceAudio] = []
        let status = withUnsafeMutablePointer(to: &result) { output in
            context.withContext { context in
                MeetDataBridge.read(data) { input in
                    kibble_meet_video_device_audio(input, context, requestID, output, collectAudio)
                }
            }
        }
        try MeetDataBridge.check(status)
        return result
    }

    /// Only one downstream microphone with a reported mute field can be attributed in a one-to-one call.
    static func remoteAudioMuted(from data: Data, context: Context, requestID: UInt64) throws -> Bool? {
        let result = context.withContext { context in
            MeetDataBridge.read(data) { input in
                kibble_meet_video_audio_mute(input, context, requestID)
            }
        }
        try MeetDataBridge.check(result.status)
        return result.mute_known ? result.muted : nil
    }

    private static let collectAudio: KibbleMeetVisitDeviceAudio = { output, value in
        guard let output, let row = value?.pointee,
              let device = MeetDataBridge.text(row.device) else { return }
        let audio = DeviceAudio(
            deviceName: device, muted: row.mute_known ? row.muted : nil,
            sourceSSRCs: row.ssrc == 0 ? [] : [row.ssrc]
        )
        output.assumingMemoryBound(to: [DeviceAudio].self).pointee.append(audio)
    }
}
