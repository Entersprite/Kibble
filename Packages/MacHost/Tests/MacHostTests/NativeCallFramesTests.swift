import ChatAPI
import ChatKit
import Foundation
import Testing
@testable import MacHost

struct NativeCallFramesTests {
    @Test func decodesScopedInteractionWorkAndEncodesSemanticReports() throws {
        let ticket = UUID(), command = UUID(), call = UUID(), participant = UUID()
        let wrapped = """
        {"ticket":"\(ticket)","command":"\(command)","kind":"interaction",
        "action":{"kind":"activity",
            "activity":{"action":"muteParticipants","participantIDs":["\(participant)"]}}}
        """
        let work = try ServiceCodec.decode(NativeCallWork.self, from: Data(wrapped.utf8))
        #expect(work.ticket == ticket)
        #expect(work.command == command)
        #expect(work.kind == .interaction)
        var activity = CallActivity("muteParticipants")
        activity.participantIDs = [participant]
        #expect(work.action?.activity == activity)

        let row = CallParticipantDevice(
            id: participant, displayName: "Guest", handRaised: true, role: .participant,
            handRaisedAt: Date(timeIntervalSince1970: 100)
        )
        let roster = NativeCallReport(
            ticket: ticket, kind: .participants, callID: call, participants: [row]
        )
        let decoded = try ServiceCodec.decode(RosterReport.self, from: ServiceCodec.encode(roster))
        #expect(decoded.ticket == ticket)
        #expect(decoded.callID == call)
        #expect(decoded.participants == [row])

        let cleared = NativeCallReport(ticket: ticket, kind: .participants, callID: call)
        let empty = try ServiceCodec.decode(RosterReport.self, from: ServiceCodec.encode(cleared))
        #expect(empty.participants == nil)
    }

    private struct RosterReport: Decodable {
        let ticket: UUID
        let callID: UUID
        let participants: [CallParticipantDevice]?
    }
}
