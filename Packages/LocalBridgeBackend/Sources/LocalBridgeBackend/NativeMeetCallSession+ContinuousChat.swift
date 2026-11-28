import ChatKit
import GChatBridgeCore

extension NativeMeetCallSession {
    func reconcileContinuousChat(_ snapshot: MeetActivityCollections.Snapshot, group: String?) {
        if let access = snapshot.hostAccess,
           MeetHostPolicy.acceptsGrant(
               previous: hostControls.continuousChatAccess?.version,
               version: access.version, enabled: access.canUseContinuousChat
           ) {
            hostControls.continuousChatAccess = (access.version, access.canUseContinuousChat)
        }
        guard let version = snapshot.versions[1], snapshot.space != nil else { return }
        let group = group.flatMap(Self.continuousChatConversation)
        switch MeetHostPolicy.route(
            previous: activityVersions[1], version: version, same: group == hostControls.continuousChatGroup
        ) {
        case .replace: hostControls.continuousChatGroup = group
        case .clear: hostControls.continuousChatGroup = nil
        case .keep: break
        }
    }

    func updateContinuousChatRoute() {
        guard hostControls.continuousChatAccess?.eligible == true, !unavailableActivityFields.contains(1),
              let id = hostControls.continuousChatGroup else {
            activities.meetingChat = nil
            return
        }
        activities.meetingChat = CallMeetingChat(conversationID: id, canSend: canSendMeetingChat)
    }

    private static func continuousChatConversation(_ groupID: String) -> Conversation.ID? {
        var space = SpaceId()
        space.spaceID = groupID
        var group = GroupId()
        group.spaceID = space
        return ChannelEventMapping.conversationID(group)
    }
}
