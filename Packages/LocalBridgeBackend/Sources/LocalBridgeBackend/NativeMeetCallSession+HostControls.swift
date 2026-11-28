import ChatKit
import Foundation
import GChatBridgeCore

extension NativeMeetCallSession {
    struct HostControlsState {
        var settings: CallHostSettings?
        var access: MeetActivityCollections.HostAccess?
        var removalGrant: (version: UInt64, enabled: Bool)?
        var sharedPinGrant: (version: UInt64, enabled: Bool)?
        var waitingRoomChatGrant: (version: UInt64, enabled: Bool)?
        var waitingParticipants: [String: CallWaitingParticipant] = [:]
        var waitingAccess: AdmissionAccess?
        var waitingRoomEnabled: Bool?
        var savedJoiningBeforeHostAllowed: Bool?
        var savedAccessPreset: MeetActivityWire.AccessPreset?
        var savedJoinRequestsAllowed: Bool?
        var continuousChatGroup: Conversation.ID?
        var continuousChatAccess: (version: UInt64, eligible: Bool)?
        var reactionsLocked = false
        var activeChatMessagesAllowed: Bool?
        var savedChatMessagesAllowed: Bool?
        var activeScreenSharingAllowed: Bool?
        var savedScreenSharingAllowed: Bool?
        var activeMicrophoneAllowed: Bool?
        var activeCameraAllowed: Bool?
        var microphoneInterruptionVersion = 0
        var remoteMute = RemoteMuteState()
    }

    struct LocalCapturePermissions {
        let microphone: Bool
        let camera: Bool
        let screen: Bool
    }

    enum HostActivity: String {
        case hostManagement, allowReactions, allowChatMessages, allowScreenSharing
        case allowMicrophone, allowCamera, allowJoiningBeforeHost, allowJoinRequests

        func value(in settings: CallHostSettings) -> Bool? {
            switch self {
            case .hostManagement: settings.managementEnabled
            case .allowReactions: settings.reactionsAllowed
            case .allowChatMessages: settings.chatMessagesAllowed
            case .allowScreenSharing: settings.screenSharingAllowed
            case .allowMicrophone: settings.microphoneAllowed
            case .allowCamera: settings.cameraAllowed
            case .allowJoiningBeforeHost: settings.joiningBeforeHostAllowed
            case .allowJoinRequests: settings.meetingAccess?.joinRequestsAllowed
            }
        }

        var wireField: MeetActivityWire.HostSetting {
            switch self {
            case .hostManagement: .management
            case .allowReactions: .reactions
            case .allowChatMessages: .chatMessages
            case .allowScreenSharing: .screenSharing
            case .allowMicrophone: .microphone
            case .allowCamera: .camera
            case .allowJoiningBeforeHost: .allowJoiningBeforeHost
            case .allowJoinRequests: .allowJoinRequests
            }
        }
    }

    private func hostSettings(_ policy: MeetHostPolicy.Observation) -> CallHostSettings? {
        guard let management = policy.management, let locked = policy.reactionsLocked else { return nil }
        return CallHostSettings(
            managementEnabled: management, reactionsAllowed: !locked,
            chatMessagesAllowed: policy.chatWithDefault, screenSharingAllowed: policy.screen,
            microphoneAllowed: policy.microphone, cameraAllowed: policy.camera,
            joiningBeforeHostAllowed: policy.joiningBeforeHost, waitingRoomEnabled: policy.waitingRoom,
            meetingAccess: policy.preset.map { preset in
                CallMeetingAccess(
                    preset: preset.rawValue, availablePresets: policy.availablePresets.map(\.rawValue),
                    joinRequestsAllowed: policy.joinRequests
                )
            }
        )
    }

    func reconcileHostControls(_ snapshot: MeetActivityCollections.Snapshot) {
        defer { reconcileWaitingParticipants(snapshot.devices) }
        let policy = snapshot.space.map(MeetHostPolicy.observe)
        reconcileContinuousChat(snapshot, group: policy?.continuousChat)
        reconcileSharedPinGrant(snapshot.hostAccess)
        reconcileWaitingRoomChatGrant(snapshot.hostAccess)
        if let access = snapshot.hostAccess,
           MeetHostPolicy.acceptsGrant(
               previous: hostControls.removalGrant?.version, version: access.version,
               enabled: access.canRemoveParticipants
           ) {
            hostControls.removalGrant = (access.version, access.canRemoveParticipants)
        }
        if let access = snapshot.hostAccess, MeetHostPolicy.acceptsRole(
            previous: hostControls.access,
            observed: access
        ) {
            hostControls.access = access
        }
        guard let version = snapshot.versions[1], let policy,
              activityVersions[1].map({ version > $0 }) ?? true else { return }
        hostControls.settings = hostSettings(policy)
        hostControls.waitingRoomEnabled = policy.waitingRoom
        hostControls.savedJoiningBeforeHostAllowed = policy.savedJoiningBeforeHost
        hostControls.savedAccessPreset = policy.savedPreset
        hostControls.savedJoinRequestsAllowed = policy.savedJoinRequests
        hostControls.activeChatMessagesAllowed = policy.chat
        hostControls.savedChatMessagesAllowed = policy.savedChat
        hostControls.savedScreenSharingAllowed = policy.savedScreen
        if let allowed = policy.screen {
            hostControls.activeScreenSharingAllowed = allowed
        }
        if let allowed = policy.microphone {
            hostControls.activeMicrophoneAllowed = allowed
        }
        if let allowed = policy.camera {
            hostControls.activeCameraAllowed = allowed
        }
        if let locked = policy.reactionsLocked {
            hostControls.reactionsLocked = locked
        }
    }

    private var providerPermissions: MeetHostPolicy.Permissions {
        MeetHostPolicy.permissions(
            role: hostControls.access?.role,
            restrictions: .init(
                chat: hostControls.activeChatMessagesAllowed, legacyLock: activityChatLocked,
                microphone: hostControls.activeMicrophoneAllowed, camera: hostControls.activeCameraAllowed,
                screen: hostControls.activeScreenSharingAllowed
            )
        )
    }

    var canSendMeetingChat: Bool {
        providerPermissions.chat
    }

    var canStartPresentation: Bool {
        providerPermissions.screen
    }

    var localCapturePermissions: LocalCapturePermissions {
        let permissions = providerPermissions
        return LocalCapturePermissions(
            microphone: permissions.microphone,
            camera: permissions.camera,
            screen: permissions.screen
        )
    }

    private func verifyHostAction(_ action: String) async throws -> (UInt64, CallHostSettings) {
        let before = try await device.activityCollections(refreshHostAccess: true)
        try await check()
        await reconcileActivities(before)
        try await check()
        guard !isSuspended, disconnectedAt == nil,
              let access = before.hostAccess, access.canManage,
              access.version == hostControls.access?.version,
              let version = before.versions[1], version == activityVersions[1],
              let space = before.space, let settings = activities.hostSettings,
              hostSettings(MeetHostPolicy.observe(space)) == settings,
              matchesSavedHostSetting(action, in: space),
              activities.availableActions.contains(action) else {
            throw ChatError.unsupported(capability: "meetingHostControls")
        }
        return (version, settings)
    }

    func endConference(_ activity: CallActivity) async throws {
        guard activity.enabled else { throw ChatError.unsupported(capability: "meetingHostControls") }
        _ = try await verifyHostAction(activity.action)
        try await device.endConference()
    }

    func updateHostSetting(_ setting: HostActivity, enabled: Bool) async throws {
        if setting == .allowJoiningBeforeHost, deniedActivities.contains(setting.rawValue) {
            throw ChatError.unsupported(capability: "meetingHostControls")
        }
        let space = await device.activitySpace
        let (version, settings) = try await verifyHostAction(setting.rawValue)
        guard !matchesHostSetting(setting, enabled: enabled, settings: settings) else { return }
        let request = try MeetActivityWire.hostSetting(
            setting.wireField, space: space, enabled: enabled, requestID: UUID()
        )
        try await writeHostSetting(request, after: version) { settings in
            matchesHostSetting(setting, enabled: enabled, settings: settings)
        }
    }

    func updateMeetingAccess(_ activity: CallActivity) async throws {
        guard activity.options.count == 1,
              let preset = MeetActivityWire.AccessPreset(rawValue: activity.options[0])
        else { throw ChatError.unsupported(capability: "meetingAccess") }
        let space = await device.activitySpace
        let (version, settings) = try await verifyHostAction(activity.action)
        guard let access = settings.meetingAccess, access.availablePresets.contains(preset.rawValue)
        else { throw ChatError.unsupported(capability: "meetingAccess") }
        guard access.preset != preset.rawValue || hostControls.savedAccessPreset != preset else { return }
        let request = try MeetActivityWire.meetingAccessPreset(preset, space: space, requestID: UUID())
        try await writeHostSetting(request, after: version) { settings in
            settings.meetingAccess?.preset == preset.rawValue && hostControls.savedAccessPreset == preset
        }
    }

    private func writeHostSetting(
        _ request: MeetActivityWire.Request, after version: UInt64, matches: (CallHostSettings) -> Bool
    ) async throws {
        _ = try await device.performActivity(request)
        try await check()
        let after = try await device.activityCollections(refreshHostAccess: true)
        try await check()
        await reconcileActivities(after)
        try await check()
        guard let revision = after.versions[1], revision > version, revision == activityVersions[1],
              let settings = hostControls.settings, matches(settings) else {
            throw ChatError.transport("The host setting change could not be confirmed.")
        }
    }

    private func matchesHostSetting(
        _ setting: HostActivity,
        enabled: Bool,
        settings: CallHostSettings
    ) -> Bool {
        MeetHostPolicy.confirms(
            setting.wireField, enabled: enabled, displayed: setting.value(in: settings),
            activeChat: hostControls.activeChatMessagesAllowed,
            saved: .init(
                chat: hostControls.savedChatMessagesAllowed, screen: hostControls.savedScreenSharingAllowed,
                joining: hostControls.savedJoiningBeforeHostAllowed,
                requests: hostControls.savedJoinRequestsAllowed
            )
        )
    }

    private func matchesSavedHostSetting(_ action: String, in space: Data) -> Bool {
        let policy = MeetHostPolicy.observe(space)
        return switch action {
        case "setMeetingAccess":
            policy.savedPreset == hostControls.savedAccessPreset
        case HostActivity.allowChatMessages.rawValue:
            policy.savedChat
                == hostControls.savedChatMessagesAllowed
        case HostActivity.allowScreenSharing.rawValue:
            policy.savedScreen
                == hostControls.savedScreenSharingAllowed
        case HostActivity.allowJoiningBeforeHost.rawValue:
            policy.savedJoiningBeforeHost == hostControls
                .savedJoiningBeforeHostAllowed
        case HostActivity.allowJoinRequests.rawValue:
            policy.savedJoinRequests == hostControls
                .savedJoinRequestsAllowed
        default: true
        }
    }
}
