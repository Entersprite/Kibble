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

func evaluate(_ fields: [Substring]) throws -> String {
    let suite = MeetAudioOffer.SRTPSuite(rawValue: UInt64(fields[0]) ?? 0)!
    let offer = try MeetAudioOffer(
        sdp: String(decoding: bytes(fields[3]), as: UTF8.self),
        srtpSuite: suite, collections: fields[1] == "1", streamControl: fields[2] == "1"
    )
    guard fields.count == 5 else { return "\(offer.dataMid ?? "-") \(hex(offer.clientConfiguration))" }
    return try hex(Data(offer.answer(serverConfiguration: bytes(fields[4])).utf8))
}

while let line = readLine() {
    do { try print(evaluate(line.split(separator: " ", omittingEmptySubsequences: false))) }
    catch let error as MeetAudioOffer.AnswerFailure { print(error.rawValue) }
    catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch MeetCallWire.WireError.invalidIdentifier { print("invalid") }
    catch { print("unexpected") }
}
