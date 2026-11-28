import ChatKit
import ChatRules
import Foundation
internal import KibbleServiceFFI

/// Converts typed event payloads into the writes and effects selected by Rust.
package enum ServiceReducer {
    package static func reduce(_ event: ChatEvent) -> Reduction {
        let plan = kibble_service_reduce(input(for: event))
        let writes = [plan.first, plan.second, plan.third, plan.fourth].flatMap {
            Self.writes(for: Int($0), event: event)
        }
        return Reduction(writes: writes, effects: effects(plan.effect, event: event))
    }

    static func effects(for event: ChatEvent) -> [SyncEffect] {
        effects(kibble_service_reduce(input(for: event)).effect, event: event)
    }

    static func hasEffects(for event: ChatEvent) -> Bool {
        Int(kibble_service_reduce(input(for: event)).effect) != KIBBLE_EFFECT_NO_EFFECT
    }

    private static func writes(for action: Int, event: ChatEvent) -> [StoreWrite] {
        switch (action, event) {
        case (KIBBLE_WRITE_NO_WRITE, _): []
        case (KIBBLE_WRITE_CLEAR_LAST_ERROR, _): [.setLastError(nil)]
        case (KIBBLE_WRITE_UPSERT_HISTORY, let .historyLoaded(update)):
            update.messages.map(StoreWrite.upsertMessage)
        case (KIBBLE_WRITE_UPSERT_HISTORY_KEEPING_REACTIONS, let .historyLoaded(update)):
            update.messages.map(StoreWrite.upsertMessageKeepingReactions)
        default:
            [singleWrite(for: action, event: event)]
        }
    }

    private static func singleWrite(for action: Int, event: ChatEvent) -> StoreWrite {
        guard let write = messageWrite(action, event) ?? directoryWrite(action, event)
            ?? conversationWrite(action, event) ?? activityWrite(action, event) ?? sessionWrite(action, event)
        else { preconditionFailure("Invalid Rust projection action for event") }
        return write
    }

    private static func messageWrite(_ action: Int, _ event: ChatEvent) -> StoreWrite? {
        switch (action, event) {
        case (KIBBLE_WRITE_UPSERT_MESSAGE_KEEPING_REACTIONS, let .messageReceived(message)),
             (KIBBLE_WRITE_UPSERT_MESSAGE_KEEPING_REACTIONS, let .messageUpdated(message)):
            .upsertMessageKeepingReactions(message)
        case (KIBBLE_WRITE_MARK_UNREAD, let .messageReceived(message)):
            .markUnread(conversation: message.conversationID, sender: message.sender, at: message.createdAt)
        case (KIBBLE_WRITE_INVALIDATE_MESSAGE_PINS, let .messageReceived(message)),
             (KIBBLE_WRITE_INVALIDATE_MESSAGE_PINS, let .messageUpdated(message)):
            .invalidateMessagePins(message.conversationID)
        case (KIBBLE_WRITE_INVALIDATE_MESSAGE_PINS, let .messagePinsChanged(conversation)),
             (KIBBLE_WRITE_INVALIDATE_MESSAGE_PINS, let .messageDeleted(_, conversation)):
            .invalidateMessagePins(conversation)
        case (KIBBLE_WRITE_MARK_MESSAGE_DELETED, let .messageDeleted(id, conversation)):
            .markMessageDeleted(id: id, in: conversation)
        case (KIBBLE_WRITE_SET_REACTIONS, let .reactionChanged(id, reactions)):
            .setReactions(messageID: id, reactions: reactions)
        case (KIBBLE_WRITE_REPLACE_MESSAGE_PINS, let .messagePinsLoaded(conversation, pins)):
            .replaceMessagePins(conversation: conversation, pins: pins)
        default: nil
        }
    }

    private static func directoryWrite(_ action: Int, _ event: ChatEvent) -> StoreWrite? {
        switch (action, event) {
        case (KIBBLE_WRITE_REPLACE_CONVERSATIONS, let .conversationsChanged(conversations)):
            .replaceConversations(conversations)
        case (KIBBLE_WRITE_UPSERT_CONVERSATION, let .conversationUpdated(conversation)):
            .upsertConversation(conversation)
        case (KIBBLE_WRITE_CLASSIFY_CONVERSATION, let .conversationClassified(conversation)):
            .classifyConversation(conversation)
        case (KIBBLE_WRITE_SET_LOCAL_MEMBER, let .selfIdentified(member)): .setLocalMember(member.id)
        case (KIBBLE_WRITE_UPSERT_MEMBERS, let .selfIdentified(member)): .upsertMembers([member])
        case (KIBBLE_WRITE_UPSERT_MEMBERS, let .membersChanged(_, members)),
             (KIBBLE_WRITE_UPSERT_MEMBERS, let .membersResolved(members)):
            .upsertMembers(members)
        case (KIBBLE_WRITE_SET_MEMBERSHIP, let .membersChanged(conversation, members)):
            .setMembership(conversation: conversation, members: members.map(\.id))
        default: nil
        }
    }

    private static func conversationWrite(_ action: Int, _ event: ChatEvent) -> StoreWrite? {
        switch (action, event) {
        case (KIBBLE_WRITE_SET_MEETING_METADATA, let .meetingMetadataChanged(conversation, meeting)):
            .setMeetingMetadata(conversation: conversation, meeting: meeting)
        case (KIBBLE_WRITE_SET_MEETING_METADATA_LOADING, let .meetingMetadataLoadingChanged(loading)):
            .setMeetingMetadataLoading(loading)
        case (KIBBLE_WRITE_REMOVE_CONVERSATION, let .conversationRemoved(conversation, before)):
            .removeConversation(conversation: conversation, historyBefore: before)
        case (KIBBLE_WRITE_SET_CONVERSATION_UNREAD_MARK,
              let .conversationUnreadMarkChanged(conversation, at)):
            .setConversationUnreadMark(conversation: conversation, at: at)
        case (KIBBLE_WRITE_SET_CONVERSATION_NOTIFICATION_SETTINGS,
              let .conversationNotificationSettingsChanged(conversation, level, muted, until)):
            .setConversationNotificationSettings(
                conversation: conversation, level: level, muted: muted, muteUntil: until
            )
        case (KIBBLE_WRITE_APPLY_THREAD_CHANGE, let .threadChanged(thread, conversation, change)):
            .applyThreadChange(thread: thread, conversation: conversation, change: change)
        case (KIBBLE_WRITE_SET_UNREAD_THREADS, let .unreadThreadsChanged(conversation, unread)):
            .setUnreadThreads(conversation: conversation, hasUnread: unread)
        default: nil
        }
    }

    private static func activityWrite(_ action: Int, _ event: ChatEvent) -> StoreWrite? {
        switch (action, event) {
        case (KIBBLE_WRITE_SET_READ_STATE, let .readStateChanged(conversation, at, unread)):
            .setReadState(conversation: conversation, lastReadAt: at, unread: unread)
        case (KIBBLE_WRITE_SET_TYPING, let .typingChanged(conversation, member, typing)):
            .setTyping(conversation: conversation, member: member, isTyping: typing)
        case (KIBBLE_WRITE_SET_SCOPED_TYPING, let .scopedTypingChanged(update)): .setScopedTyping(update)
        case (KIBBLE_WRITE_SET_READ_RECEIPTS, let .readReceiptsChanged(update)): .setReadReceipts(update)
        case (KIBBLE_WRITE_SET_PRESENCE, let .presenceChanged(member, presence, until)):
            .setPresence(member: member, presence: presence, doNotDisturbUntil: until)
        case (KIBBLE_WRITE_SET_STATUS, let .statusChanged(member, status)):
            .setStatus(member: member, status: status)
        case (KIBBLE_WRITE_SET_CALENDAR, let .calendarChanged(member, schedule)):
            .setCalendar(member: member, schedule: schedule)
        default: nil
        }
    }

    private static func sessionWrite(_ action: Int, _ event: ChatEvent) -> StoreWrite? {
        switch (action, event) {
        case (KIBBLE_WRITE_SET_CONNECTION_STATE, let .connectionStateChanged(state)):
            .setConnectionState(state)
        case (KIBBLE_WRITE_SET_AVAILABILITY, let .availabilityChanged(availability)):
            .setAvailability(availability)
        case (KIBBLE_WRITE_SET_MENTION_BACKFILL, let .mentionBackfillChanged(status)):
            .setMentionBackfill(status)
        case (KIBBLE_WRITE_SET_RESOURCE_SYNC_STATUS, let .resourceSyncChanged(status)):
            .setResourceSyncStatus(status)
        case (KIBBLE_WRITE_SET_LAST_ERROR, let .backendError(error)): .setLastError(error)
        case (KIBBLE_WRITE_INVALIDATE_REPLICA_HISTORY, .historyInvalidated): .invalidateReplicaHistory
        case (KIBBLE_WRITE_INVALIDATE_CONVERSATION_HISTORY, let .conversationHistoryInvalidated(ids)):
            .invalidateConversationHistory(ids)
        case (KIBBLE_WRITE_RECONCILE_THREAD, let .historyLoaded(update)):
            reconcileThread(update)
        default: nil
        }
    }

    private static func reconcileThread(_ update: MessageHistoryUpdate) -> StoreWrite? {
        guard let thread = update.threadID, let conversation = update.conversationID else { return nil }
        return .reconcileThread(
            thread: thread, conversation: conversation, keeping: update.messages.map(\.id)
        )
    }

    private static func effects(_ effect: UInt8, event: ChatEvent) -> [SyncEffect] {
        switch (Int(effect), event) {
        case (KIBBLE_EFFECT_NO_EFFECT, _): []
        case (KIBBLE_EFFECT_RELOAD_CONVERSATIONS, .gap): [.reloadConversations]
        case (KIBBLE_EFFECT_RELOAD_MESSAGES, let .gap(.conversation(conversation), _)):
            [.reloadMessages(conversation)]
        case (KIBBLE_EFFECT_ANNOUNCE_ARRIVAL, let .messageReceived(message)): [.announceArrival(message)]
        case (KIBBLE_EFFECT_WITHDRAW_ANNOUNCEMENTS, let .readStateChanged(conversation, at, _)):
            [.withdrawAnnouncements(conversation, upTo: at)]
        case (KIBBLE_EFFECT_WITHDRAW_ALL_ANNOUNCEMENTS, let .conversationRemoved(conversation, _)):
            [.withdrawAnnouncements(conversation, upTo: .distantFuture)]
        default: preconditionFailure("Invalid Rust effect for event")
        }
    }
}

private extension ServiceReducer {
    static func input(for event: ChatEvent) -> KibbleReductionInput {
        var input = KibbleReductionInput()
        input.event = eventTag(event)
        switch event {
        case let .connectionStateChanged(state):
            input.connection = connectionTag(state)
        case let .messageReceived(message):
            input.reply = message.isReply
            input.deleted = message.isDeleted
            input.pin_activity = message.activity == .pinnedMessage
        case let .historyLoaded(update):
            input.history_keeps_reactions = update.keepsReactions
            input.history_complete = update.isComplete
            input.history_scoped_to_thread = update.threadID != nil && update.conversationID != nil
        case let .threadChanged(_, _, change):
            if case .unknown = change { break }
            input.thread_change_known = true
        case let .gap(scope, _):
            if case .conversation = scope { input.gap_conversation = true }
        default: break
        }
        return input
    }

    // This exhaustively maps ChatEvent discriminators to their ABI values.
    // swiftlint:disable:next cyclomatic_complexity
    static func eventTag(_ event: ChatEvent) -> UInt8 {
        let tag = switch event {
        case .unknown: KIBBLE_EVENT_UNKNOWN
        case .connectionStateChanged: KIBBLE_EVENT_CONNECTION_STATE_CHANGED
        case .selfIdentified: KIBBLE_EVENT_SELF_IDENTIFIED
        case .conversationsChanged: KIBBLE_EVENT_CONVERSATIONS_CHANGED
        case .conversationUpdated: KIBBLE_EVENT_CONVERSATION_UPDATED
        case .meetingMetadataChanged: KIBBLE_EVENT_MEETING_METADATA_CHANGED
        case .meetingMetadataLoadingChanged: KIBBLE_EVENT_MEETING_METADATA_LOADING_CHANGED
        case .conversationRemoved: KIBBLE_EVENT_CONVERSATION_REMOVED
        case .conversationUnreadMarkChanged: KIBBLE_EVENT_CONVERSATION_UNREAD_MARK_CHANGED
        case .conversationNotificationSettingsChanged: KIBBLE_EVENT_CONVERSATION_NOTIFICATION_SETTINGS_CHANGED
        case .messageReceived: KIBBLE_EVENT_MESSAGE_RECEIVED
        case .messageUpdated: KIBBLE_EVENT_MESSAGE_UPDATED
        case .messagePinsChanged: KIBBLE_EVENT_MESSAGE_PINS_CHANGED
        case .messagePinsLoaded: KIBBLE_EVENT_MESSAGE_PINS_LOADED
        case .historyLoaded: KIBBLE_EVENT_HISTORY_LOADED
        case .mentionBackfillChanged: KIBBLE_EVENT_MENTION_BACKFILL_CHANGED
        case .messageDeleted: KIBBLE_EVENT_MESSAGE_DELETED
        case .reactionChanged: KIBBLE_EVENT_REACTION_CHANGED
        case .scopedTypingChanged: KIBBLE_EVENT_SCOPED_TYPING_CHANGED
        case .readReceiptsChanged: KIBBLE_EVENT_READ_RECEIPTS_CHANGED
        case .typingChanged: KIBBLE_EVENT_TYPING_CHANGED
        case .readStateChanged: KIBBLE_EVENT_READ_STATE_CHANGED
        case .membersChanged: KIBBLE_EVENT_MEMBERS_CHANGED
        case .membersResolved: KIBBLE_EVENT_MEMBERS_RESOLVED
        case .presenceChanged: KIBBLE_EVENT_PRESENCE_CHANGED
        case .statusChanged: KIBBLE_EVENT_STATUS_CHANGED
        case .calendarChanged: KIBBLE_EVENT_CALENDAR_CHANGED
        case .availabilityChanged: KIBBLE_EVENT_AVAILABILITY_CHANGED
        case .threadChanged: KIBBLE_EVENT_THREAD_CHANGED
        case .unreadThreadsChanged: KIBBLE_EVENT_UNREAD_THREADS_CHANGED
        case .gap: KIBBLE_EVENT_GAP
        case .conversationClassified: KIBBLE_EVENT_CONVERSATION_CLASSIFIED
        case .historyInvalidated: KIBBLE_EVENT_HISTORY_INVALIDATED
        case .conversationHistoryInvalidated: KIBBLE_EVENT_CONVERSATION_HISTORY_INVALIDATED
        case .resourceSyncChanged: KIBBLE_EVENT_RESOURCE_SYNC_CHANGED
        case .backendError: KIBBLE_EVENT_BACKEND_ERROR
        case .messageStarChanged: KIBBLE_EVENT_MESSAGE_STAR_CHANGED
        case .unsentMessagesChanged: KIBBLE_EVENT_UNSENT_MESSAGES_CHANGED
        case .conversationSectionsChanged: KIBBLE_EVENT_CONVERSATION_SECTIONS_CHANGED
        }
        return UInt8(tag)
    }

    static func connectionTag(_ state: ConnectionState) -> UInt8 {
        let tag = switch state {
        case .idle: KIBBLE_CONNECTION_IDLE
        case .connecting: KIBBLE_CONNECTION_CONNECTING
        case .connected: KIBBLE_CONNECTION_CONNECTED
        case .reconnecting: KIBBLE_CONNECTION_RECONNECTING
        case .disconnected: KIBBLE_CONNECTION_DISCONNECTED
        case .unknown: KIBBLE_CONNECTION_UNKNOWN
        }
        return UInt8(tag)
    }
}
