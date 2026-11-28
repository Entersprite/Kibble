import Foundation
import Testing
@testable import GChatBridgeCore

struct MeetHostedActivityTests {
    @Test func privateActivityFrameCarriesSettingsAndFreshResourceSelectors() throws {
        let space = "spaces/demo"
        let requestID = UUID()
        let setting = try MeetActivityWire.hostSetting(
            .allowJoiningBeforeHost, space: space, enabled: false, requestID: requestID
        )
        let settingFrame = MeetDeviceTransition(setting.activity)
        let fields = try encodedActivity(settingFrame, action: "hostSetting")
        #expect(settingFrame.method == "MeetingSpaceService/UpdateMeetingSpace")
        #expect(!settingFrame.deviceExtension)
        #expect(fields["setting"] as? String == "allowJoiningBeforeHost")
        #expect(fields["enabled"] as? Bool == false)
        #expect(fields["requestID"] as? String == requestID.uuidString)

        let resource = "questionSeries/current/questions/answer"
        let current = MeetProto.string(1, resource) + MeetProto.number(6, 1) +
            MeetProto.number(7, 1) + MeetProto.string(112, "kept by the Rust provider")
        let request = try MeetActivityWire.answerQuestion(current)
        let answer = try encodedActivity(.init(request.activity), action: "answerQuestion")
        #expect(answer.count == 1)
        #expect(answer["name"] as? String == resource)

        let opening = try MeetActivityWire.initializeRooms(space: space)
        let initialization = try encodedActivity(.init(opening.activity), action: "initializeRooms")
        #expect(initialization.isEmpty)
        let raise = try encodedActivity(.init(.raiseHand), action: "raiseHand")
        #expect(raise.isEmpty)
    }

    private func encodedActivity(
        _ transition: MeetDeviceTransition, action: String
    ) throws -> [String: Any] {
        let encoded = try JSONEncoder().encode(transition)
        let frame = try #require(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        #expect(frame["kind"] as? String == "activity")
        let activity = try #require(frame["activity"] as? [String: Any])
        return try #require(activity[action] as? [String: Any])
    }
}
