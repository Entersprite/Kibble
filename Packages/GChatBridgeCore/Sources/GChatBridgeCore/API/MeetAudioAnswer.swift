import Foundation
internal import KibbleCoreFFI

public extension MeetAudioOffer {
    /// Fixed failure stages only. Never retain a server value or underlying
    /// parser error in a reportable error.
    enum AnswerFailure: String, Error, Sendable {
        case configuration = "server configuration"
        case dtls = "DTLS fingerprint or role"
        case ice = "ICE credentials"
        case codecs = "audio codecs"
        case extensions = "RTP extensions"
        case candidates = "ICE candidates"
    }

    /// Rebuild the answer for the native peer from Meet's server configuration.
    func answer(serverConfiguration data: Data) throws -> String {
        var answer = Data()
        let status = withUnsafeMutablePointer(to: &answer) { output in
            MeetDataBridge.read(sdp) { offer in
                MeetDataBridge.read(data) { server in
                    kibble_meet_rtc_answer(offer, collections, server, output, MeetDataBridge.append)
                }
            }
        }
        try Self.checkAnswer(status)
        return String(decoding: answer, as: UTF8.self)
    }

    internal static func checkAnswer(_ status: UInt8) throws {
        switch Int(status) {
        case KIBBLE_MEET_OK: return
        case KIBBLE_MEET_RTC_DTLS: throw AnswerFailure.dtls
        case KIBBLE_MEET_RTC_ICE: throw AnswerFailure.ice
        case KIBBLE_MEET_RTC_CODECS: throw AnswerFailure.codecs
        case KIBBLE_MEET_RTC_EXTENSIONS: throw AnswerFailure.extensions
        case KIBBLE_MEET_RTC_CANDIDATES: throw AnswerFailure.candidates
        default: throw AnswerFailure.configuration
        }
    }

    internal static func validRemoteCredential(_ value: String, minimum: Int) -> Bool {
        guard minimum >= 0 else { return false }
        return MeetDataBridge.read(Data(value.utf8)) { kibble_meet_rtc_credential($0, minimum) }
    }
}
