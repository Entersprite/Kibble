import Foundation

public extension MeetActivityWire {
    enum HostSetting: String, Encodable, Sendable {
        case management, reactions, chatMessages, screenSharing, microphone, camera
        case allowJoiningBeforeHost, allowJoinRequests

        var wireValue: UInt8 {
            switch self {
            case .management: 1
            case .reactions: 2
            case .chatMessages: 3
            case .screenSharing: 4
            case .microphone: 5
            case .camera: 6
            case .allowJoiningBeforeHost: 7
            case .allowJoinRequests: 8
            }
        }
    }

    static func hostSetting(
        _ setting: HostSetting,
        space: String,
        enabled: Bool,
        requestID: UUID
    ) throws -> Request {
        try Request(
            activity: .hostSetting(setting: setting, enabled: enabled, requestID: requestID),
            body: MeetHostPolicy.write(space: space, request: requestID, setting: setting, enabled: enabled)
        )
    }
}
