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

func readSources(_ input: Substring) throws -> [MeetVideoSource?] {
    try input.split(separator: ",").map { source in
        guard source != "-" else { return nil }
        let tracks = source.split(separator: "/")
        guard let primary = tracks.first.flatMap({ UInt32($0) }) else { fatalError("Invalid fixture source") }
        return try MeetVideoSource(
            primary: primary,
            retransmission: tracks.dropFirst().first.flatMap { UInt32($0) }
        )
    }
}

func evaluate(_ fields: [Substring]) throws -> String {
    let suite = MeetAudioOffer.SRTPSuite(rawValue: UInt64(fields[0]) ?? 0)!
    let offer = try MeetVideoOffer(sdp: String(decoding: bytes(fields[1]), as: UTF8.self), srtpSuite: suite)
    if fields.count == 2 {
        return "\(offer.receivingCapacity) \(offer.source.primary) \(offer.source.retransmission ?? 0) "
            + hex(offer.audio.clientConfiguration) + " " + hex(offer.clientConfiguration)
    }
    let answer = try offer.answer(
        serverConfiguration: bytes(fields[2]),
        receivingSources: readSources(fields[3])
    )
    return hex(Data(answer.utf8))
}

while let line = readLine() {
    do { try print(evaluate(line.split(separator: " ", omittingEmptySubsequences: false))) }
    catch let error as MeetAudioOffer.AnswerFailure { print(error.rawValue) }
    catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch MeetCallWire.WireError.invalidIdentifier { print("invalid") }
    catch { print("unexpected") }
}
