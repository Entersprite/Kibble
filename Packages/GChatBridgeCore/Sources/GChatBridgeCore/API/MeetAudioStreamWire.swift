import Foundation
internal import KibbleCoreFFI

/// Legacy audio-stream RPC carried by Meet's dcrpc data channel. Encoding a
/// packet does not open a channel, register a stream, or announce microphone state.
public enum MeetAudioStreamWire {
    /// Identity of this call's registered upstream audio stream. Never substitute
    /// a remote stream or reuse identifiers from another media session.
    public struct Stream: Sendable {
        fileprivate let sessionID: String
        fileprivate let conferenceID: String
        fileprivate let streamID: String

        public init(mediaSession: String, conferenceID: String, streamID: String) throws {
            guard MeetDeviceWire.validMediaSession(mediaSession),
                  MeetAudioStreamWire.validIdentifier(conferenceID),
                  MeetAudioStreamWire.validIdentifier(streamID) else {
                throw MeetCallWire.WireError.invalidIdentifier
            }
            sessionID = String(mediaSession.dropFirst("mediasessions/".count))
            self.conferenceID = conferenceID
            self.streamID = streamID
        }

        fileprivate func withIdentity<T>(_ use: (KibbleMeetAudioIdentity) -> T) -> T {
            MeetDataBridge.read(Data(("mediasessions/" + sessionID).utf8)) { session in
                MeetDataBridge.read(Data(conferenceID.utf8)) { conference in
                    MeetDataBridge.read(Data(streamID.utf8)) { stream in
                        use(KibbleMeetAudioIdentity(session: session, conference: conference, stream: stream))
                    }
                }
            }
        }
    }

    /// Raw protobuf for an uncompressed channel. The request header must be
    /// supplied by the current call's adapter; no captured browser header is
    /// compiled in. Only a registered stream may be modified by the caller.
    public static func mute(
        stream: Stream, muted: Bool, requestID: UInt64, requestHeader: Data
    ) throws -> Data {
        try write(stream, ssrc: nil, muted: muted, requestID: requestID, header: requestHeader)
    }

    /// Both success layers matter: google.rpc.Status code0 at outer4, and
    /// legacy response header status1 (not0) inside modify2/header1. Meet's
    /// client also accepts an empty stream list and inherits empty parent keys
    /// from the current collection. True means a scoped echo was validated;
    /// false means the request was acknowledged without an echo.
    @discardableResult
    public static func confirmMute(
        from data: Data, stream: Stream, muted: Bool, requestID: UInt64
    ) throws -> Bool {
        try confirm(from: data, stream: stream, ssrc: nil, muted: muted, requestID: requestID)
    }

    /// Register the current sender before modifying it. i$g carries native
    /// SSRCs in stream8/SSRC1; U7g selects add4, with response variant5.
    public static func register(
        stream: Stream, ssrc: UInt32, muted: Bool, requestID: UInt64, requestHeader: Data
    ) throws -> Data {
        try write(stream, ssrc: ssrc, muted: muted, requestID: requestID, header: requestHeader)
    }

    @discardableResult
    public static func confirmRegistration(
        from data: Data, stream: Stream, ssrc: UInt32, muted: Bool, requestID: UInt64
    ) throws -> Bool {
        try confirm(from: data, stream: stream, ssrc: ssrc, muted: muted, requestID: requestID)
    }

    private static func packedSSRCs(_ data: Data) throws -> [UInt64] {
        var result: [UInt64] = []
        var value: UInt64 = 0
        var shift = 0
        for byte in data {
            guard shift < 35, result.count < 8 else { throw MeetCallWire.WireError.malformedResponse }
            value |= UInt64(byte & 127) << shift
            if byte < 128 {
                guard value <= UInt32.max else { throw MeetCallWire.WireError.malformedResponse }
                result.append(value)
                value = 0; shift = 0
            } else {
                shift += 7
            }
        }
        guard shift == 0 else { throw MeetCallWire.WireError.malformedResponse }
        return result
    }

    public static func matchesRequest(_ data: Data, requestID: UInt64) -> Bool {
        MeetDataBridge.read(data) { kibble_meet_audio_matches($0, requestID) }
    }

    /// Fixed enum diagnostics only: never server descriptions or identifiers.
    public static func replyDiagnostic(_ data: Data) -> String {
        guard data.count <= 1_000_000, let status = try? MeetProto.payload(4, data) else {
            return "outer status absent or invalid"
        }
        let code = (try? MeetProto.value(1, status)) ?? (status.isEmpty ? 0 : nil)
        let outer = code.flatMap { $0 <= 16 ? String($0) : nil } ?? "unrecognized"
        let variants = [2, 5].filter { !ProtoFieldScan.payloads(ofField: $0, in: data).isEmpty }
        guard variants.count == 1, let operation = try? MeetProto.payload(variants[0], data),
              let header = try? MeetProto.payload(1, operation), let legacy = try? MeetProto.value(1, header),
              legacy <= 16 else { return "outer code " + outer + "; legacy status absent or invalid" }
        let echoes = ProtoFieldScan.fields(in: operation).fields.filter { $0.number == 4 }.count
        return "outer code " + outer + "; legacy status " + String(legacy)
            + "; stream echoes " + String(echoes)
    }

    private static func write(
        _ stream: Stream, ssrc: UInt32?, muted: Bool, requestID: UInt64, header: Data
    ) throws -> Data {
        var frame = Data()
        let command = KibbleMeetAudioCommand(
            request: requestID, ssrc: ssrc ?? 0, registration: ssrc != nil, muted: muted
        )
        let status = withUnsafeMutablePointer(to: &frame) { output in
            stream.withIdentity { identity in
                MeetDataBridge.read(header) {
                    kibble_meet_audio_write(identity, command, $0, output, MeetDataBridge.append)
                }
            }
        }
        try MeetDataBridge.check(status)
        return frame
    }

    private static func confirm(
        from data: Data, stream: Stream, ssrc: UInt32?, muted: Bool, requestID: UInt64
    ) throws -> Bool {
        let command = KibbleMeetAudioCommand(
            request: requestID, ssrc: ssrc ?? 0, registration: ssrc != nil, muted: muted
        )
        let result = stream.withIdentity { identity in
            MeetDataBridge.read(data) { kibble_meet_audio_confirm($0, identity, command) }
        }
        try MeetDataBridge.check(result.status)
        return result.echo
    }

    private static func muteFlag(_ data: Data) throws -> UInt64 {
        guard ProtoFieldScan.fields(in: data).fields.contains(where: { $0.number == 10 }) else { return 0 }
        let state = try MeetProto.payload(10, data)
        try MeetProto.validate(state)
        guard ProtoFieldScan.fields(in: state).fields.contains(where: { $0.number == 1 }) else { return 0 }
        return try MeetProto.value(1, state)
    }

    private static func validIdentifier(_ value: String) -> Bool {
        !value.isEmpty && value.utf8.count <= 128 && value.utf8.allSatisfy { (33 ... 126).contains($0) }
    }

    private static func contextText(_ field: Int, _ data: Data) throws -> String? {
        try MeetProto.validate(data)
        // Meet-14 m5g/n5g: falsey parent getters inherit the current collection's
        // keys. Only absent or a single empty string may inherit native scope;
        // duplicate, mistyped, malformed or foreign supplied values must reject.
        guard ProtoFieldScan.fields(in: data).fields.contains(where: { $0.number == field }) else {
            return nil
        }
        let bytes = try MeetProto.payload(field, data)
        guard !bytes.isEmpty else { return nil }
        return try MeetProto.text(field, data)
    }
}

public extension MeetAudioStreamWire {
    /// Compare only with this call's expected values. Never render a returned
    /// identifier, SSRC, message or unknown numeric value.
    static func registrationDiagnostic(
        from data: Data, stream: Stream, ssrc: UInt32, muted: Bool, requestID: UInt64
    ) -> String {
        guard data.count <= 1_000_000, (try? MeetProto.validate(data)) != nil else {
            return "reply structure invalid"
        }
        var checks = ["request " + diagnosticValue(try? MeetProto.value(1, data), expected: requestID)]
        guard let operation = try? MeetProto.payload(5, data) else {
            return (checks + ["add response missing or invalid"]).joined(separator: "; ")
        }
        guard let echo = try? MeetProto.payload(4, operation) else {
            return (checks + ["stream echo missing or invalid"]).joined(separator: "; ")
        }
        for (field, label, expected) in [(1, "direction", UInt64(2)), (2, "media kind", UInt64(1))] {
            checks.append(label + " " + diagnosticValue(
                try? MeetProto.value(field, echo), expected: expected
            ))
        }
        for (field, label, expected) in [
            (3, "session", stream.sessionID), (4, "stream", stream.streamID), (
                5,
                "conference",
                stream.conferenceID
            )
        ] {
            if field != 4, let inherited = try? contextIsInherited(field, echo), inherited {
                checks.append(label + " inherited from current call")
                continue
            }
            checks.append(label + " " + diagnosticValue(
                try? MeetProto.text(field, echo), expected: expected
            ))
        }
        checks.append("mute " + diagnosticValue(try? muteFlag(echo), expected: muted ? 1 : 0))
        if let source = try? MeetProto.payload(8, echo), (try? MeetProto.validate(source)) != nil {
            var values = ProtoFieldScan.varintValues(ofField: 1, in: source)
            for packed in ProtoFieldScan.payloads(ofField: 1, in: source) {
                guard let decoded = try? packedSSRCs(packed) else {
                    return (checks + ["SSRC invalid"]).joined(separator: "; ")
                }
                values += decoded
            }
            checks.append("SSRC " + (values == [UInt64(ssrc)] ? "matches" : "differs"))
        } else {
            checks.append("SSRC missing or invalid")
        }
        return checks.joined(separator: "; ")
    }

    private static func diagnosticValue<T: Equatable>(_ value: T?, expected: T?) -> String {
        guard let value, let expected else { return "missing or invalid" }
        return value == expected ? "matches" : "differs"
    }

    private static func contextIsInherited(_ field: Int, _ data: Data) throws -> Bool {
        try contextText(field, data) == nil
    }
}
