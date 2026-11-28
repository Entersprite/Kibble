import Foundation

/// Device intent for the embedded provider. The adapter sends no provider body.
public struct MeetDeviceTransition: Encodable, Sendable {
    public enum Kind: String, Encodable, Sendable {
        case register, join, leave, moderate, activity
    }

    enum Moderation: String, Encodable, Sendable {
        case pin, remove, sendToWaitingRoom, block, mute, acknowledgeMute, respondToWaiting, role,
             endConference
    }

    private struct Command: Encodable, Sendable {
        let action: Moderation
        let targets: [String]
        let enabled: Bool?
        let bulk: Bool
    }

    public let kind: Kind
    public var mediaSession: String?
    public var presentation: Bool?
    public var supportsWaitingRoom: Bool?
    public var device: String?
    private var command: Command?
    private var activity: MeetActivityCommand?

    public var method: String {
        if let activity {
            return activity.method
        }
        return switch (command?.action, command?.bulk) {
        case (.block, _): "MeetingDeviceService/BlockUser"
        case (.role, _): "MeetingDeviceService/ChangeMeetingRole"
        case (.endConference, _): "MeetingSpaceService/EndConference"
        case (.mute, true), (.respondToWaiting, true): "MeetingDeviceService/BulkUpdateMeetingDevices"
        default: "MeetingDeviceService/" + (kind == .register ? "CreateMeetingDevice" : "UpdateMeetingDevice")
        }
    }

    public var deviceExtension: Bool {
        method.hasPrefix("MeetingDeviceService/")
    }

    public var timeoutMilliseconds: Int64 {
        command?.action == .acknowledgeMute ? 5000 : 20000
    }

    init(
        _ kind: Kind, mediaSession: String? = nil, presentation: Bool? = nil,
        supportsWaitingRoom: Bool? = nil, device: String? = nil
    ) {
        self.kind = kind
        self.mediaSession = mediaSession
        self.presentation = presentation
        self.supportsWaitingRoom = supportsWaitingRoom
        self.device = device
    }

    init(_ action: Moderation, targets: [String] = [], enabled: Bool? = nil, bulk: Bool = false) {
        self.init(.moderate)
        command = Command(action: action, targets: targets, enabled: enabled, bulk: bulk)
    }

    init(_ activity: MeetActivityCommand) {
        self.init(.activity)
        self.activity = activity
    }
}

public typealias MeetDeviceExchange = @Sendable (MeetDeviceTransition, String) async throws -> HTTPResponse
