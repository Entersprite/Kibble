import Foundation

func hex(_ bytes: Data) -> String {
    bytes.map { String(format: "%02x", $0) }.joined()
}

func bytes(_ value: Substring) -> Data {
    var input = value.utf8.makeIterator()
    var data = Data([0xAA, 0xBB])
    while let high = input.next(), let low = input.next() {
        let pair = String(decoding: [high, low], as: UTF8.self)
        guard let byte = UInt8(pair, radix: 16) else { fatalError("Invalid fixture hex") }
        data.append(byte)
    }
    return data.dropFirst(2)
}

func channel(_ value: MeetMediaSessionWire.StreamControlChannel) -> String {
    let lifetime = value.maxPacketLifeTime.map(String.init) ?? "-"
    let retransmits = value.maxRetransmits.map(String.init) ?? "-"
    return "\(value.id):\(value.ordered):\(lifetime):\(retransmits):\(value.compression == .gzip)"
}

let stream = try MeetAudioStreamWire.Stream(
    mediaSession: "mediasessions/fixture", conferenceID: "conference", streamID: "stream"
)

func decode(_ parts: [Substring]) throws -> String {
    let data = bytes(parts[2])
    let value = UInt64(parts[1]) ?? 0
    switch parts[0] {
    case "create":
        return try hex(MeetMediaSessionWire.create(clientConfiguration: data))
    case "session":
        let result = try MeetMediaSessionWire.session(from: data.base64EncodedData())
        return "\(result.name):\(hex(result.serverConfiguration))"
    case "offers":
        return hex(MeetMediaSessionWire.requestingActivityChannels(in: data, allowsGzipCaptions: value != 0))
    case "control":
        return try MeetMediaSessionWire.streamControlChannel(serverConfiguration: data).map(channel) ?? "none"
    case "activities":
        let result = try MeetMediaSessionWire.activityChannels(
            serverConfiguration: data, allowsGzipCaptions: value != 0
        )
        return result.sorted { $0.key.rawValue < $1.key.rawValue }
            .map { $0.key.rawValue + ":" + channel($0.value) }.joined(separator: ",")
    case "register":
        return try hex(MeetAudioStreamWire.register(
            stream: stream, ssrc: 400_001, muted: true, requestID: value, requestHeader: data
        ))
    case "mute":
        return try hex(MeetAudioStreamWire.mute(
            stream: stream, muted: false, requestID: value, requestHeader: data
        ))
    case "registered":
        let echo = try MeetAudioStreamWire.confirmRegistration(
            from: data, stream: stream, ssrc: 400_001, muted: true, requestID: value
        )
        return String(echo)
    case "muted":
        let echo = try MeetAudioStreamWire.confirmMute(
            from: data, stream: stream, muted: false, requestID: value
        )
        return String(echo)
    case "matches":
        return String(MeetAudioStreamWire.matchesRequest(data, requestID: value))
    default:
        fatalError("Unknown fixture operation")
    }
}

while let line = readLine() {
    let parts = line.split(separator: " ", omittingEmptySubsequences: false)
    do { print(try decode(parts)) }
    catch let error as MeetMediaSessionWire.StreamControlFailure { print(error.rawValue) }
    catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch MeetCallWire.WireError.invalidIdentifier { print("invalid") }
    catch { print("unexpected") }
}
