import Foundation
internal import KibbleCoreFFI

/// Bundled audio, a VP8 sender and independent native video receivers.
public struct MeetVideoOffer: Sendable {
    public let audio: MeetAudioOffer
    public let source: MeetVideoSource
    public let clientConfiguration: Data
    public let receivingCapacity: Int
    let sdp: Data

    public init(sdp: String, srtpSuite: MeetAudioOffer.SRTPSuite = .aeadAES256GCM) throws {
        let bytes = Data(sdp.utf8)
        var audioSDP = Data()
        var videoConfiguration = Data()
        let result = withUnsafeMutablePointer(to: &audioSDP) { audio in
            withUnsafeMutablePointer(to: &videoConfiguration) { configuration in
                MeetDataBridge.read(bytes) { input in
                    kibble_meet_rtc_video_offer(input, audio, configuration, MeetDataBridge.append)
                }
            }
        }
        try MeetDataBridge.check(result.status)
        audio = try MeetAudioOffer(
            sdp: String(decoding: audioSDP, as: UTF8.self),
            srtpSuite: srtpSuite, collections: true, streamControl: true
        )
        source = try MeetVideoSource(wire: result.source)
        receivingCapacity = Int(result.receiving_capacity)
        clientConfiguration = audio.clientConfiguration + videoConfiguration
        self.sdp = bytes
    }
}
