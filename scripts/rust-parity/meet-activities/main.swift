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
    let data = bytes(fields[1])
    switch fields[0] {
    case "sync":
        return hex(MeetActivityCollections.sync(space: String(decoding: data, as: UTF8.self)))
    case "strict", "isolate":
        let body = data.base64EncodedData()
        let space = "spaces/demo"
        let result = try fields[0] == "isolate" ? MeetActivityCollections.availableSnapshot(
            body,
            space: space
        )
            : MeetActivityCollections.decode(body, space: space)
        let versions = result.versions.sorted { $0.key < $1.key }.map { "\($0.key):\($0.value)" }
            .joined(separator: ",")
        let unavailable = result.unavailableFields.sorted().map(String.init).joined(separator: ",")
        let single = [result.space, result.breakout].map { $0.map(hex) ?? "-" }.joined(separator: ";")
        let collections = [
            result.messages,
            result.polls,
            result.pollSeries,
            result.questions,
            result.questionSeries,
            result.users
        ].map { $0.map { $0.map(hex).joined(separator: ",") } ?? "-" }
            .joined(separator: ";")
        let globals = [
            (4, "pollSeries/global/polls/one"),
            (5, "pollSeries/global"),
            (6, "questionSeries/global/questions/one"),
            (7, "questionSeries/global")
        ].map {
            String(result.containsGlobalResource($0.1, field: $0.0, space: space))
        }.joined(separator: ",")
        return [versions, unavailable, single, collections, globals].joined(separator: "|")
    case "confirm":
        let fixture = try JSONDecoder().decode(ConfirmationFixture.self, from: data)
        try NativeMeetCallSession(activities: fixture.state).confirmActivity(
            fixture.activity,
            baseline: fixture.baseline
        )
        return "confirmed"
    default:
        fatalError("Unknown fixture operation")
    }
}

while let line = readLine() {
    do { try print(evaluate(line.split(separator: " ", omittingEmptySubsequences: false))) }
    catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch ChatError.transport { print("unconfirmed") }
    catch { print("unexpected") }
}
