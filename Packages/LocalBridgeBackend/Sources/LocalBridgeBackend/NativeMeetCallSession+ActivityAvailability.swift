import ChatKit
import Foundation
import GChatBridgeCore

extension NativeMeetCallSession {
    var canMessageWaitingRoom: Bool {
        hostControls.waitingRoomChatGrant?.enabled == true
            && assignedActivityChannels?.contains(.messages) == true
    }

    static let activitiesBeforeFirstSnapshot = MeetHostPolicy.beforeSnapshot()

    func updateActivityAvailability() {
        let settings = hostControls.settings
        let access = settings?.meetingAccess
        var input = MeetHostPolicy.ActionInput()
        input.role = hostControls.access?.role
        input.denied = deniedActivities
        input.unavailable = unavailableActivityFields
        input.activePreset = access.flatMap { MeetActivityWire.AccessPreset(rawValue: $0.preset) }
        input.availablePresets = access?.availablePresets
            .compactMap(MeetActivityWire.AccessPreset.init(rawValue:)) ?? []
        input.hasHostSettings = settings != nil
        input.management = settings?.managementEnabled == true
        input.canRemove = hostControls.removalGrant?.enabled == true
        input.canPinEveryone = hostControls.sharedPinGrant?.enabled == true
        input.waitingRoom = settings?.waitingRoomEnabled == true
        input.joiningKnown = settings?.joiningBeforeHostAllowed != nil
        input.joinRequestsKnown = access?.joinRequestsAllowed != nil
        input.chatKnown = settings?.chatMessagesAllowed != nil
        input.screenKnown = settings?.screenSharingAllowed != nil
        input.microphoneKnown = settings?.microphoneAllowed != nil
        input.cameraKnown = settings?.cameraAllowed != nil
        input.keepHand = activities.automaticHandLowering != nil
        input.channelsKnown = assignedActivityChannels != nil
        input.messages = assignedActivityChannels?.contains(.messages) == true
        input.reactions = assignedActivityChannels?.contains(.reactions) == true
        input.captions = assignedActivityChannels?.contains(.captions) == true
        input.chatAllowed = canSendMeetingChat
        input.waitingChatAllowed = canMessageWaitingRoom
        input.reactionsLocked = hostControls.reactionsLocked
        input.pollsAccepting = pollSeries != nil && pollsAccepting
        input.questionsAccepting = questionSeries != nil && questionsAccepting
        input.roomsOpen = activities.rooms.contains(where: \.isOpen)
        input.roomsClosing = activities.breakoutClosing == true
        let result = MeetHostPolicy.actions(input)
        activities.hostSettings = result.publishesSettings ? settings : nil
        activities.sharedPinLimit = input.canPinEveryone ? Self.sharedPinLimit : nil
        if !input.waitingChatAllowed {
            clearWaitingRoomMessages()
        }
        activities.availableActions = result.names
        updateContinuousChatRoute()
    }

    func updateActivityCollectionFailures(_ unavailable: Set<Int>, confirmed: Set<Int>) {
        let previous = unavailableActivityFields
        unavailableActivityFields.formUnion(unavailable)
        unavailableActivityFields.subtract(confirmed)
        if unavailable.contains(8) {
            // A retained room URL cannot authorize Join after its state fails validation.
            activities.rooms = []
            activities.breakoutClosing = nil
            activities.breakoutClosed = nil
        }
        guard previous != unavailableActivityFields, !unavailableActivityFields.isEmpty else { return }
        let fields = unavailableActivityFields.sorted().map(String.init).joined(separator: ",")
        lines.append("Native meeting activities: unavailable collection fields " + fields
            + "; values withheld. Core call state remains independent.")
    }
}
