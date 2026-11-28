use crate::reduction::{ConnectionState, Event, reduce};

#[repr(C)]
pub struct Input {
    event: u8,
    connection: u8,
    reply: bool,
    deleted: bool,
    pin_activity: bool,
    history_keeps_reactions: bool,
    history_complete: bool,
    history_scoped_to_thread: bool,
    thread_change_known: bool,
    gap_conversation: bool,
}

#[repr(C)]
pub struct Plan {
    first: u8,
    second: u8,
    third: u8,
    fourth: u8,
    effect: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_service_reduce(input: Input) -> Plan {
    let event = match input.event {
        1 => Event::ConnectionStateChanged(match input.connection {
            0 => ConnectionState::Idle,
            1 => ConnectionState::Connecting,
            2 => ConnectionState::Connected,
            3 => ConnectionState::Reconnecting,
            4 => ConnectionState::Disconnected,
            _ => ConnectionState::Unknown,
        }),
        2 => Event::SelfIdentified,
        3 => Event::ConversationsChanged,
        4 => Event::ConversationUpdated,
        5 => Event::MeetingMetadataChanged,
        6 => Event::MeetingMetadataLoadingChanged,
        7 => Event::ConversationRemoved,
        8 => Event::ConversationUnreadMarkChanged,
        9 => Event::ConversationNotificationSettingsChanged,
        10 => Event::MessageReceived {
            reply: input.reply,
            deleted: input.deleted,
            pinned: input.pin_activity,
        },
        11 => Event::MessageUpdated,
        12 => Event::MessagePinsChanged,
        13 => Event::MessagePinsLoaded,
        14 => Event::HistoryLoaded {
            keeps_reactions: input.history_keeps_reactions,
            complete: input.history_complete,
            scoped_to_thread: input.history_scoped_to_thread,
        },
        15 => Event::MentionBackfillChanged,
        16 => Event::MessageDeleted,
        17 => Event::ReactionChanged,
        18 => Event::ScopedTypingChanged,
        19 => Event::ReadReceiptsChanged,
        20 => Event::TypingChanged,
        21 => Event::ReadStateChanged,
        22 => Event::MembersChanged,
        23 => Event::MembersResolved,
        24 => Event::PresenceChanged,
        25 => Event::StatusChanged,
        26 => Event::CalendarChanged,
        27 => Event::AvailabilityChanged,
        28 => Event::ThreadChanged {
            recognized: input.thread_change_known,
        },
        29 => Event::UnreadThreadsChanged,
        30 => Event::Gap {
            conversation: input.gap_conversation,
        },
        31 => Event::ConversationClassified,
        32 => Event::HistoryInvalidated,
        33 => Event::ConversationHistoryInvalidated,
        34 => Event::ResourceSyncChanged,
        35 => Event::BackendError,
        36 => Event::MessageStarChanged,
        37 => Event::UnsentMessagesChanged,
        38 => Event::ConversationSectionsChanged,
        _ => Event::Unknown,
    };
    let reduction = reduce(event);
    let [first, second, third, fourth] = reduction.slots();
    Plan {
        first,
        second,
        third,
        fourth,
        effect: reduction.effect as u8,
    }
}
