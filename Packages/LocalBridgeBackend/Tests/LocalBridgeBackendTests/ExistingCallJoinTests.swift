import ChatKit
import Foundation
import GChatBridgeCore
import Testing
@testable import LocalBridgeBackend

private enum ExistingCallFixture {
    static func group(
        reference: String = "existing-secret", status: Int32 = 1, conference: String = "first-conference"
    )
        throws -> Result<HTTPResponse, any Error> {
        var response = GetGroupResponse()
        response.group.groupID.dmID.dmID = "valid-dm"
        response.membershipState = .memberJoined
        var payload = SpaceIntegrationPayload()
        payload.type = 5
        payload.callIntegrationPayload.callStatus = status
        payload.callIntegrationPayload.callMetadata.meetMetadata.meetingType = 1
        payload.callIntegrationPayload.callMetadata.meetMetadata.meetingCode = reference
        payload.callIntegrationPayload.callMetadata.meetMetadata.conferenceName = conference
        response.group.spaceIntegrationPayloads = [payload]
        return try .success(HTTPResponse(
            status: 200,
            headers: HTTPHeaders([]),
            body: response.serializedData()
        ))
    }

    static func preparation(
        finalReference: String = "existing-secret", finalConference: String = "first-conference"
    ) throws -> [Result<
        HTTPResponse,
        any Error
    >] {
        let fixtures = MeetDMCallTrialTests()
        var resolved = try NativeMeetFixture.responses()[0].get()
        resolved.headers = HTTPHeaders(fields: resolved.headers.fields + [.init(
            name: "X-Goog-Meeting-Debugid", value: "conference-sentinel"
        )])
        return try [
            fixtures.loadingResponses()[0],
            group(),
            fixtures.preparingResponses()[0],
            .success(resolved)
        ]
            + [group(reference: finalReference, conference: finalConference)]
    }
}

@Suite(.timeLimit(.minutes(1)))
struct ExistingCallJoinTests {
    @MainActor @Test func hostedIncomingUsesTheDeviceIntentWithoutInvitationCredentials() async throws {
        let responses = LocalBridgeAudioCallServiceTests().nativeResponses()
        let resolution = try Self.hostedResolution(responses[1].get())
        let base = ScriptedTransport(Array(responses.dropFirst(2)))
        let direct = ScriptedTransport([])
        let (trial, _) = try await MeetDMCallTrialTests().trial(direct)
        let media = MediaFactory()
        let service = LocalBridgeAudioCallService(trial: trial, mediaFactory: { media.make() })
        let recipient = AudioCallRecipient(
            conversationID: .init("dm/pair"), memberID: .init("peer"), displayName: "Canonical peer"
        )
        let id = UUID(), url = try #require(URL(string: "https://meet.google.com/abc-defg-hij"))
        try await service.joinHostedDirect(
            at: url, callID: id, direct: .init(recipient: recipient, beforeRing: nil, incoming: true),
            resolution: resolution
        ) { request, body in
            try await Self.fixtureSignal(request, body: body, transport: base)
        }
        #expect(service.snapshot?.id == id)
        #expect(service.snapshot?.direction == .incoming)
        #expect(media.engines.first?.isConnected == true)
        let requests = await base.sent
        let registration = try #require(requests.first { $0.url.path.hasSuffix("/CreateMeetingDevice") }?
            .body)
        let intent = try JSONDecoder().decode(DeviceIntentRecord.self, from: registration)
        #expect(intent.kind == "register")
        #expect(intent.mediaSession == "mediasessions/native")
        #expect(intent.device == nil)
        #expect(!requests.contains { $0.url.path.hasSuffix("/CreateMeetingInvite") })
        try await service.hangUp(callID: id)
        #expect(await direct.sent.isEmpty)
        await service.stop()
    }

    @MainActor @Test(arguments: [false, true])
    func hostedDirectConnectsBeforeTheOptionalRing(ring: Bool) async throws {
        let responses = LocalBridgeAudioCallServiceTests().nativeResponses(outgoing: ring)
        let resolution = try Self.hostedResolution(responses[1].get())
        let base = ScriptedTransport(Array(responses.dropFirst(2)))
        let direct = ScriptedTransport([])
        let (trial, _) = try await MeetDMCallTrialTests().trial(direct)
        let media = MediaFactory()
        let service = LocalBridgeAudioCallService(trial: trial, mediaFactory: { media.make() })
        let id = UUID(), url = try #require(URL(string: "https://meet.google.com/abc-defg-hij"))
        let recipient = AudioCallRecipient(
            conversationID: .init("dm/pair"), memberID: .init("peer"), displayName: "Canonical peer"
        )
        var ready = false
        var beforeRing: (@MainActor @Sendable () async throws -> Void)?
        if ring {
            beforeRing = {
                #expect(media.engines.first?.isConnected == true)
                #expect(await !base.sent.contains { $0.url.path.hasSuffix("/CreateMeetingInvite") })
                ready = true
            }
        }

        try await service.joinHostedDirect(
            at: url, callID: id, direct: .init(recipient: recipient, beforeRing: beforeRing),
            resolution: resolution
        ) { request, body in
            try await Self.fixtureSignal(request, body: body, transport: base)
        }
        #expect(ready == ring)
        #expect(service.snapshot?.id == id)
        #expect(service.snapshot?.recipient == recipient)
        #expect(service.snapshot?.direction == .outgoing)
        #expect(service.snapshot?.phase == (ring ? .ringing : .connecting))
        #expect(service.conversationSnapshot == nil)
        let first = try #require(await base.sent.first)
        #expect(first.url.path.hasSuffix("/CreateMediaSession"))
        let invitations = await base.sent.filter { $0.url.path.hasSuffix("/CreateMeetingInvite") }
        #expect(invitations.count == (ring ? 1 : 0))
        try await service.hangUp(callID: id)
        #expect(await direct.sent.isEmpty)
        await service.stop()
    }

    @MainActor @Test(arguments: [false, true])
    func hostedJoinUsesTheResolvedProviderSessionWithoutFetchingItAgain(conversation: Bool) async throws {
        let responses = LocalBridgeAudioCallServiceTests().nativeResponses()
        let resolution = try Self.hostedResolution(responses[1].get())
        let base = ScriptedTransport(Array(responses.dropFirst(2)))
        let direct = ScriptedTransport([])
        let (trial, _) = try await MeetDMCallTrialTests().trial(direct)
        let media = MediaFactory()
        let service = LocalBridgeAudioCallService(trial: trial, mediaFactory: { media.make() })
        let id = UUID(), url = try #require(URL(string: "https://meet.google.com/abc-defg-hij"))
        let target = conversation ? ConversationCallTarget(
            conversationID: .init("space/one"), displayName: "Canonical group"
        ) : nil

        try await service.joinHostedMeeting(
            at: url, callID: id, media: .init(), resolution: resolution, conversation: target
        ) { request, body in
            try await Self.fixtureSignal(request, body: body, transport: base)
        }
        let engine = try #require(media.engines.first)
        #expect(engine.isConnected && engine.requests.count == 1)
        #expect(service.conversationSnapshot?.target == (target ?? .init(
            meetingURL: url,
            displayName: "Meeting"
        )))
        let requests = await base.sent
        let first = try #require(requests.first)
        #expect(first.url.path.hasSuffix("/CreateMediaSession"))
        let registration = try #require(requests.first { $0.url.path.hasSuffix("/CreateMeetingDevice") })
        #expect(registration.headers["x-goog-meeting-token"] == "10;resolved")
        #expect(requests.contains { $0.url.path.hasSuffix("/UpdateMeetingDevice") })
        #expect(registration.headers["x-goog-ext-174067345-bin"] == "CgIIAw==")
        #expect(!requests.contains {
            $0.url.path == "/call" || ["ResolveMeetingSpace", "CreateMeetingInvite"]
                .contains($0.url.lastPathComponent)
        })
        try await service.hangUp(callID: id)
        #expect(await direct.sent.isEmpty)
        await service.stop()
    }

    @MainActor @Test func hostedJoinDrainsAcceptedRegistrationAndLeavesWhenStopped() async throws {
        let responses = LocalBridgeAudioCallServiceTests().nativeResponses()
        let resolution = try Self.hostedResolution(responses[1].get())
        let base = try ScriptedTransport([responses[2], responses[3], #require(responses.last)])
        let held = CallServiceTransport(
            base, hold: "CreateMeetingDevice", agenda: HTTPResponse(
                status: 200,
                headers: HTTPHeaders([]),
                body: Data()
            ),
            holdAgendaToken: nil
        )
        let (trial, _) = try await MeetDMCallTrialTests().trial(ScriptedTransport([]))
        let media = MediaFactory()
        let service = LocalBridgeAudioCallService(trial: trial, mediaFactory: { media.make() })
        let url = try #require(URL(string: "https://meet.google.com/abc-defg-hij"))
        let joining = Task {
            try await service.joinHostedMeeting(
                at: url, callID: UUID(), media: .init(), resolution: resolution
            ) { request, body in
                try await Self.fixtureSignal(request, body: body, transport: held)
            }
        }
        for _ in 0 ..< 200 {
            if await held.started {
                break
            }
            try await Task.sleep(for: .milliseconds(5))
        }
        let stopping = Task { await service.stop() }
        for _ in 0 ..< 200 where media.engines.first?.closed != true {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(await held.started)
        #expect(media.engines.first?.closed == true)
        await held.release()
        await stopping.value
        _ = await joining.result
        let updates = await base.sent.filter { $0.url.path.hasSuffix("/UpdateMeetingDevice") }
        let leave = try #require(updates.first)
        #expect(updates.count == 1)
        #expect(leave.headers["x-goog-meeting-token"] == "20;registered")
        let intent = try JSONDecoder().decode(DeviceIntentRecord.self, from: #require(leave.body))
        #expect(intent.kind == "leave")
        #expect(intent.device == "spaces/demo/devices/one")
    }

    private static func hostedResolution(_ resolved: HTTPResponse) throws -> HostedMeetingResolution {
        let spaceResponse = String(decoding: resolved.body, as: UTF8.self)
        let frame = """
        {"apiKey":"fixture-key","accountIndex":2,"referer":"https://meet.google.com/call?authuser=2",
        "rtcClientId":"CAAQARgCKAM=","debugId":"dbg_web_fixture","streamApplication":7,
        "streamClientVersion":"fixture-client","spaceResponse":"\(spaceResponse)","token":"10;resolved"}
        """
        return try JSONDecoder().decode(HostedMeetingResolution.self, from: Data(frame.utf8))
    }

    private static func fixtureSignal(
        _ request: HostedMeetRequest, body: Data, transport: any HTTPTransport
    ) async throws -> (HostedMeetResponse, Data) {
        if request.method == "MeetingCalendarAgendaService/FetchCalendarEvent" {
            return (.init(status: 200, token: nil, debugId: nil, etag: nil), Data())
        }
        var headers: [(String, String)] = []
        if let token = request.token {
            headers.append(("x-goog-meeting-token", token))
        }
        if request.deviceExtension {
            headers.append(("x-goog-ext-174067345-bin", "CgIIAw=="))
        }
        let url =
            try #require(URL(string: "https://meet.google.com/$rpc/google.rtc.meetings.v1.\(request.method)"))
        let payload: Data
        if let transition = request.transition {
            #expect(body.isEmpty)
            payload = try JSONEncoder().encode(transition)
        } else {
            payload = body
        }
        let response = try await transport.send(.init(
            method: .post,
            url: url,
            headers: HTTPHeaders(headers),
            body: payload
        ))
        return (.init(
            status: response.status, token: response.headers["x-goog-meeting-token"],
            debugId: response.headers["x-goog-meeting-debugid"], etag: response.headers["etag"]
        ), response.body)
    }

    private struct DeviceIntentRecord: Decodable {
        let kind: String
        let mediaSession: String?
        let device: String?
    }

    @Test func preparationResolvesTheCurrentReferenceAndCannotRing() async throws {
        let fixtures = MeetDMCallTrialTests()
        let transport = try ScriptedTransport(fixtures.loadingResponses() + ExistingCallFixture.preparation())
        let (trial, _) = try await fixtures.trial(transport)
        let person = try #require(try await trial.loadPeople().first)
        let prepared = try await trial.prepareExisting(person: person.id)
        #expect(await trial.prepared?.permitsInvitation == false)
        await #expect(throws: MeetDMCallTrialError.callNotPrepared) {
            try await trial.ring(preparedID: prepared.id)
        }
        await #expect(throws: MeetDMCallTrialError.callNotPrepared) {
            try await trial.prepareRingAfterBrowserJoin(preparedID: prepared.id)
        }
        let requests = await transport.sent
        let resolution = try #require(requests.first { $0.url.path.hasSuffix("ResolveMeetingSpace") })
        #expect(resolution.body == NativeMeetFixture.string(1, "existing-secret"))
        #expect(requests.allSatisfy { !$0.url.path.hasSuffix("ResolveForHangoutsChat") })
        #expect(requests.allSatisfy { !$0.url.path.hasSuffix("CreateMeetingInvite") })
        #expect(await trial.report.contains("existing-secret") == false)
        await trial.close()
    }

    @Test(arguments: [false, true])
    func replacementDuringResolutionCannotPrepareMedia(reusesCode: Bool) async throws {
        let fixtures = MeetDMCallTrialTests()
        let transport = try ScriptedTransport(
            fixtures.loadingResponses() + ExistingCallFixture.preparation(
                finalReference: reusesCode ? "existing-secret" : "replacement",
                finalConference: "second-conference"
            )
        )
        let (trial, _) = try await fixtures.trial(transport)
        let person = try #require(try await trial.loadPeople().first)
        await #expect(throws: MeetDMCallTrialError.callChanged) {
            try await trial.prepareExisting(person: person.id)
        }
        #expect(await trial.prepared == nil)
        #expect(await trial.native == nil)
        #expect(await transport.sent.allSatisfy { !$0.url.path.hasSuffix("CreateMeetingDevice") })
        await trial.close()
    }

    @Test @MainActor func explicitJoinConnectsNativeMediaWithoutAnInvitation() async throws {
        let fixtures = LocalBridgeAudioCallServiceTests()
        let responses = try ExistingCallFixture.preparation() + fixtures.nativeResponses().dropFirst(2)
        let setup = try await fixtures.setup(Array(responses))
        try await setup.service.startListening()
        let recipient = try fixtures.recipient(setup)
        let joining: any ExistingAudioCallService = setup.service
        let id = UUID()
        try await joining.joinExisting(to: recipient, callID: id)
        #expect(setup.service.snapshot?.id == id)
        #expect(setup.service.snapshot?.phase == .connecting)
        #expect(setup.media.engines.count == 1)
        #expect(await setup.base.sent.allSatisfy { !$0.url.path.hasSuffix("CreateMeetingInvite") })
        #expect(await setup.base.sent.allSatisfy { !$0.url.path.hasSuffix("ResolveForHangoutsChat") })
        try await setup.service.hangUp(callID: id)
        #expect(setup.media.engines[0].closed)
        #expect(setup.service.snapshot?.phase == .ended)
        await setup.service.stop()
    }
}
