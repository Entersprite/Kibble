import Foundation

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

func hex(_ bytes: Data) -> String {
    bytes.map { String(format: "%02x", $0) }.joined()
}

func description(_ source: MeetVideoSource) -> String {
    "\(source.primary)/\(source.retransmission ?? 0)"
}

func evaluate(
    _ fields: [Substring],
    context: MeetVideoStreamWire.Context,
    foreign: MeetVideoStreamWire.Context
) throws -> String {
    let id = UInt64(fields[1]) ?? 0
    let option = fields[2]
    let input = bytes(fields[3])
    let extra = bytes(fields[4])
    let source = try MeetVideoSource(primary: 4001, retransmission: 4002)
    switch fields[0] {
    case "context":
        let value = try MeetVideoStreamWire.Context(
            mediaSession: String(decoding: input, as: UTF8.self), conferenceID: String(
                decoding: extra,
                as: UTF8.self
            )
        )
        return hex(value.identity(direction: 1, stream: "video"))
    case "register":
        return try hex(MeetVideoStreamWire.register(
            context: context, source: source, camera: option == "1", requestID: id, header: input
        ))
    case "mute":
        return try hex(MeetVideoStreamWire.mute(
            context: context,
            muted: option == "1",
            requestID: id,
            header: input
        ))
    case "search":
        return try hex(MeetVideoStreamWire.search(context: context, requestID: id, header: input))
    case "check-up":
        try MeetVideoStreamWire.confirm(
            from: input, context: context, source: option == "-" ? nil : source, muted: true,
            camera: option == "-" ? nil : option == "1", requestID: id
        )
        return "ok"
    case "read":
        let rows = try MeetVideoStreamWire.downstreams(from: input, context: context, requestID: id)
        let preferred = MeetVideoStreamWire.preferred(rows)?.id ?? "-"
        return rows
            .map { "\($0.id):\(description($0.source)):\($0.muted):\($0.isCamera):\($0.deviceName ?? "-")" }
            .joined(separator: ",") + " preferred=" + preferred
    case "device-audio":
        let rows = try MeetVideoStreamWire.deviceAudio(from: input, context: context, requestID: id)
        return rows.map {
            let mute = $0.muted.map(String.init) ?? "-"
            return "\($0.deviceName):\(mute):\($0.sourceSSRCs.first ?? 0)"
        }.joined(separator: ",")
    case "anonymous-audio":
        let muted = try MeetVideoStreamWire.remoteAudioMuted(from: input, context: context, requestID: id)
        return muted.map(String.init) ?? "-"
    case "view", "check-view":
        let rows = try MeetVideoStreamWire.downstreams(from: extra, context: context, requestID: 17)
        guard let stream = rows.first else { return "missing-stream" }
        let scope = option == "foreign" ? foreign : context
        if fields[0] == "view" {
            return try hex(MeetVideoStreamWire.view(
                context: scope, stream: stream, requestID: id, header: input, enabled: option != "0"
            ))
        }
        try MeetVideoStreamWire.confirmView(from: input, context: scope, stream: stream, requestID: id)
        return "ok"
    case "source":
        let value = try MeetVideoSource.parse(input)
        return description(value) + " " + hex(value.protobuf)
    default:
        fatalError("Unknown fixture operation")
    }
}

let context = try MeetVideoStreamWire.Context(
    mediaSession: "mediasessions/fixture",
    conferenceID: "conference"
)
let foreign = try MeetVideoStreamWire.Context(
    mediaSession: "mediasessions/foreign",
    conferenceID: "conference"
)

while let line = readLine() {
    do { try print(evaluate(
        line.split(separator: " ", omittingEmptySubsequences: false),
        context: context,
        foreign: foreign
    )) } catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch MeetCallWire.WireError.invalidIdentifier { print("invalid") }
    catch { print("unexpected") }
}
