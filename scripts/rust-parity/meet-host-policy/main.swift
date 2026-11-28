import Foundation

func bytes(_ value: Substring) -> Data {
    var input = value.utf8.makeIterator()
    var result = Data([0xAA, 0xBB])
    while let high = input.next(), let low = input.next() {
        let pair = String(decoding: [high, low], as: UTF8.self)
        guard let byte = UInt8(pair, radix: 16) else { fatalError("Invalid fixture hex") }
        result.append(byte)
    }
    return result.dropFirst(2)
}

func hex(_ data: Data) -> String {
    data.map { String(format: "%02x", $0) }.joined()
}

func boolean(_ value: Bool?) -> String {
    value.map(String.init) ?? "-"
}

func triState(_ value: Substring) -> Bool? {
    value == "-" ? nil : value == "1"
}

func observed(_ data: Data) -> String {
    let role = MeetActivityWire.hostSettings(in: data)
    let preset = [false, true]
        .map { MeetActivityWire.meetingAccessPreset(in: data, saved: $0)?.rawValue ?? "-" }
    let available = MeetActivityWire.availableMeetingAccessPresets(in: data).map(\.rawValue)
    let chat = [false, true].flatMap { saved in
        [false, true].map { MeetActivityWire.chatSendingPolicy(in: data, saved: saved, includingDefault: $0) }
    }
    let other = [
        role?.managementEnabled, role?.reactionsAllowed, MeetActivityWire.microphonePolicy(in: data),
        MeetActivityWire.cameraPolicy(in: data), MeetActivityWire.waitingRoomEnabled(in: data)
    ] + [false, true].flatMap { saved in
        [
            MeetActivityWire.screenSharingPolicy(in: data, saved: saved),
            MeetActivityWire.joiningBeforeHostAllowed(in: data, saved: saved),
            MeetActivityWire.joinRequestsAllowed(in: data, saved: saved)
        ]
    }
    return (preset + [available.joined(separator: ","), MeetActivityWire.continuousChatGroup(in: data) ?? "-"]
        + (chat + other).map(boolean)).joined(separator: "|")
}

let settings: [MeetActivityWire.HostSetting] = [
    .management, .reactions, .chatMessages, .screenSharing, .microphone, .camera,
    .allowJoiningBeforeHost, .allowJoinRequests
]
let request = UUID(uuidString: "EDCBA987-1234-4567-89AB-AA2B4C9120EE")!

func evaluate(_ fields: [Substring]) throws -> String {
    switch fields[0] {
    case "read": return observed(bytes(fields[1]))
    case "setting":
        let setting = settings[Int(fields[1])!]
        return try hex(MeetActivityWire.hostSetting(
            setting,
            space: String(fields[3]),
            enabled: fields[2] == "1",
            requestID: request
        ).body)
    case "preset":
        let preset = MeetActivityWire.AccessPreset(rawValue: String(fields[1]))!
        return try hex(MeetActivityWire.meetingAccessPreset(
            preset,
            space: String(fields[2]),
            requestID: request
        ).body)
    case "before": return initialActions().joined(separator: ",")
    case "actions":
        let facts = try JSONDecoder().decode(Facts.self, from: bytes(fields[1]))
        let result = currentActions(facts)
        return String(result.publishesSettings) + ":" + result.names.joined(separator: ",")
    case "permissions":
        return permissionFacts(
            role: UInt64(fields[1])!, chat: triState(fields[2]), legacy: fields[3] == "1",
            microphone: triState(fields[4]), camera: triState(fields[5]), screen: triState(fields[6])
        ).map(String.init).joined(separator: ",")
    case "revision":
        let previous = UInt64(fields[1])
        let prior = UInt64(fields[2])!
        let revision = UInt64(fields[3])!
        let role = UInt64(fields[4])!
        let enabled = fields[5] == "1"
        return [
            roleAccepted(previous, prior: prior, revision: revision, role: role),
            grantAccepted(previous, revision: revision, enabled: enabled)
        ].map(String.init)
            .joined(separator: ",")
    default: fatalError("Unknown fixture operation")
    }
}

while let line = readLine() {
    do { try print(evaluate(line.split(separator: " ", omittingEmptySubsequences: false))) }
    catch MeetCallWire.WireError.invalidIdentifier { print("invalid") }
    catch MeetCallWire.WireError.malformedResponse { print("malformed") }
    catch { print("unexpected") }
}
