import Foundation
import Testing
@testable import GChatBridgeCore

struct MeetHostedModerationTests {
    @Test func hostedModerationUsesTypedRequestsAndTheRotatedToken() async throws {
        let referer = try #require(URL(string: "https://meet.google.com/call"))
        let configuration = try #require(MeetCallConfiguration(
            apiKey: "public", accountIndex: 0,
            referer: referer,
            userAgent: "Test", rtcClientID: "CAEQABgB", debugID: "test"
        ))
        let exchange = ModerationExchange()
        let client = MeetCallClient(configuration: configuration, exchange: { _ in
            Issue.record("Hosted moderation used the raw provider transport")
            throw MeetCallWire.WireError.invalidIdentifier
        }, deviceExchange: { try await exchange.send($0, token: $1) })
        let space = try MeetCallWire.Space(
            name: "spaces/demo", code: "abc-defg-hij",
            url: #require(URL(string: "https://meet.google.com/abc-defg-hij"))
        )
        let session = MeetDeviceSession(client: client, call: .init(space: space, token: "10;resolved"))
        try await session.register(mediaSession: "mediasessions/native")
        await session.setMediaConnected(true)
        try await session.join()
        try await session.setPinForEveryone(ModerationExchange.peer, pinned: true)
        try await session.acknowledgeRemoteMute()
        #expect(try await session
            .respondToWaitingParticipants([ModerationExchange.peer], admit: false, bulk: true) == 0)
        try await session.endConference()
        try await session.leave()

        let sent = await exchange.requests
        #expect(sent.map(\.token) == [
            "10;resolved",
            "11;registered",
            "12;joined",
            "12;joined",
            "12;joined",
            "12;joined"
        ])
        #expect(sent.map(\.method) == [
            "MeetingDeviceService/CreateMeetingDevice", "MeetingDeviceService/UpdateMeetingDevice",
            "MeetingDeviceService/UpdateMeetingDevice", "MeetingDeviceService/UpdateMeetingDevice",
            "MeetingDeviceService/BulkUpdateMeetingDevices", "MeetingSpaceService/EndConference"
        ])
        #expect(sent.map(\.deviceExtension) == [true, true, true, true, true, false])
        #expect(sent.map(\.timeout) == [20000, 20000, 20000, 5000, 20000, 20000])
        #expect(sent.compactMap(\.command) == [
            .init(action: "pin", targets: [ModerationExchange.peer], enabled: true, bulk: false),
            .init(action: "acknowledgeMute", targets: [], enabled: nil, bulk: false),
            .init(action: "respondToWaiting", targets: [ModerationExchange.peer], enabled: false, bulk: true),
            .init(action: "endConference", targets: [], enabled: nil, bulk: false)
        ])
    }
}

private struct ModerationIntent: Decodable {
    let command: ModerationCommand?
}

private struct ModerationCommand: Decodable, Equatable {
    let action: String
    let targets: [String]
    let enabled: Bool?
    let bulk: Bool
}

private actor ModerationExchange {
    static let local = "spaces/demo/devices/local"
    static let peer = "spaces/demo/devices/peer"
    private(set) var requests: [ModerationRequest] = []

    func send(_ intent: MeetDeviceTransition, token: String) throws -> HTTPResponse {
        let command = try JSONDecoder().decode(ModerationIntent.self, from: JSONEncoder().encode(intent))
            .command
        requests.append(.init(
            token: token, method: intent.method, deviceExtension: intent.deviceExtension,
            timeout: intent.timeoutMilliseconds, command: command
        ))
        let row: Data
        let rotated: String?
        switch requests.count {
        case 1: (row, rotated) = (device(Self.local, state: 2), "11;registered")
        case 2: (row, rotated) = (device(Self.local, state: 1), "12;joined")
        case 3: (row, rotated) = (device(Self.peer, state: 1), nil)
        case 4: (row, rotated) = (device(Self.local, state: 1), nil)
        default: (row, rotated) = (Data(), nil)
        }
        return HTTPResponse(
            status: 200, headers: HTTPHeaders(rotated.map { [("x-goog-meeting-token", $0)] } ?? []),
            body: Data(row.base64EncodedString().utf8)
        )
    }

    private func device(_ name: String, state: UInt64) -> Data {
        MeetProto.string(1, name) + MeetProto.number(4, state)
    }
}

private struct ModerationRequest {
    let token: String
    let method: String
    let deviceExtension: Bool
    let timeout: Int64
    let command: ModerationCommand?
}
