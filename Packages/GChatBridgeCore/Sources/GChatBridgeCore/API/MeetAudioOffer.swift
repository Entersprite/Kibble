import Foundation
internal import KibbleCoreFFI

/// Native audio negotiation with an optional bundled SCTP transport.
public struct MeetAudioOffer: Sendable {
    public enum SRTPSuite: UInt64, Sendable {
        case aes128SHA180 = 1
        case aeadAES128GCM = 2
        case aeadAES256GCM = 3
    }

    let lines: [String]
    let dataMid: String?
    let sdp: Data
    let collections: Bool
    public let clientConfiguration: Data

    public init(
        sdp: String, srtpSuite: SRTPSuite = .aes128SHA180, collections: Bool = false,
        streamControl: Bool = false
    ) throws {
        let bytes = Data(sdp.utf8)
        var configuration = Data()
        let (status, audio, dataMid) = withUnsafeMutablePointer(to: &configuration) { output in
            MeetDataBridge.read(bytes) { input in
                let result = kibble_meet_rtc_offer(
                    input, UInt8(srtpSuite.rawValue), collections, streamControl, output,
                    MeetDataBridge.append
                )
                return (
                    result.status,
                    MeetDataBridge.text(result.audio),
                    MeetDataBridge.text(result.data_mid)
                )
            }
        }
        try MeetDataBridge.check(status)
        guard let audio else { throw MeetCallWire.WireError.malformedResponse }
        lines = audio.components(separatedBy: .newlines).filter { !$0.isEmpty }
        self.dataMid = dataMid
        self.sdp = bytes
        self.collections = collections
        clientConfiguration = configuration
    }
}
