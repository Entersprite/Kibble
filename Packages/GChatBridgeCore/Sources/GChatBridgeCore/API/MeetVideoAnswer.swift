import Foundation
internal import KibbleCoreFFI

public extension MeetVideoOffer {
    /// Bind a source obtained from this session's downstream collection.
    func answer(serverConfiguration data: Data, receiving source: MeetVideoSource? = nil) throws -> String {
        try answer(serverConfiguration: data, receivingSources: source.map { [$0] } ?? [])
    }

    /// Each entry binds a separate receive transceiver. Nil leaves that slot inactive.
    func answer(
        serverConfiguration data: Data,
        receivingSources sources: [MeetVideoSource?]
    ) throws -> String {
        let sources = sources.map {
            KibbleMeetRTCVideoSource(primary: $0?.primary ?? 0, retransmission: $0?.retransmission ?? 0)
        }
        var answer = Data()
        let status = withUnsafeMutablePointer(to: &answer) { output in
            sources.withUnsafeBufferPointer { sources in
                MeetDataBridge.read(sdp) { video in
                    MeetDataBridge.read(audio.sdp) { audio in
                        MeetDataBridge.read(data) { server in
                            kibble_meet_rtc_video_answer(
                                video, audio, server, sources.baseAddress, sources.count, output,
                                MeetDataBridge.append
                            )
                        }
                    }
                }
            }
        }
        guard Int(status) != KIBBLE_MEET_RTC_VIDEO_MALFORMED else {
            throw MeetCallWire.WireError.malformedResponse
        }
        try MeetAudioOffer.checkAnswer(status)
        return String(decoding: answer, as: UTF8.self)
    }
}
