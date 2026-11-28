//! Ordered projection and effects for provider-neutral chat events.
//! The caller supplies typed payloads when it executes a reduction.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Unknown,
    ConnectionStateChanged(ConnectionState),
    SelfIdentified,
    ConversationsChanged,
    ConversationUpdated,
    MeetingMetadataChanged,
    MeetingMetadataLoadingChanged,
    ConversationRemoved,
    ConversationUnreadMarkChanged,
    ConversationNotificationSettingsChanged,
    MessageReceived {
        reply: bool,
        deleted: bool,
        pinned: bool,
    },
    MessageUpdated,
    MessagePinsChanged,
    MessagePinsLoaded,
    HistoryLoaded {
        keeps_reactions: bool,
        complete: bool,
        scoped_to_thread: bool,
    },
    MentionBackfillChanged,
    MessageDeleted,
    ReactionChanged,
    ScopedTypingChanged,
    ReadReceiptsChanged,
    TypingChanged,
    ReadStateChanged,
    MembersChanged,
    MembersResolved,
    PresenceChanged,
    StatusChanged,
    CalendarChanged,
    AvailabilityChanged,
    ThreadChanged {
        recognized: bool,
    },
    UnreadThreadsChanged,
    Gap {
        conversation: bool,
    },
    ConversationClassified,
    HistoryInvalidated,
    ConversationHistoryInvalidated,
    ResourceSyncChanged,
    BackendError,
    MessageStarChanged,
    UnsentMessagesChanged,
    ConversationSectionsChanged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionState {
    Idle,
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Write {
    NoWrite = 0,
    SetConnectionState = 1,
    SetLocalMember = 2,
    UpsertMembers = 3,
    ReplaceConversations = 4,
    UpsertConversation = 5,
    SetMeetingMetadata = 6,
    SetMeetingMetadataLoading = 7,
    RemoveConversation = 8,
    SetConversationUnreadMark = 9,
    SetConversationNotificationSettings = 10,
    UpsertMessageKeepingReactions = 11,
    MarkUnread = 12,
    InvalidateMessagePins = 13,
    ReplaceMessagePins = 14,
    UpsertHistory = 15,
    UpsertHistoryKeepingReactions = 16,
    ReconcileThread = 17,
    SetMentionBackfill = 18,
    MarkMessageDeleted = 19,
    SetReactions = 20,
    SetScopedTyping = 21,
    SetReadReceipts = 22,
    SetTyping = 23,
    SetReadState = 24,
    SetMembership = 25,
    SetPresence = 26,
    SetStatus = 27,
    SetCalendar = 28,
    SetAvailability = 29,
    ApplyThreadChange = 30,
    SetUnreadThreads = 31,
    ClassifyConversation = 32,
    InvalidateReplicaHistory = 33,
    InvalidateConversationHistory = 34,
    SetResourceSyncStatus = 35,
    SetLastError = 36,
    ClearLastError = 37,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Effect {
    NoEffect = 0,
    ReloadConversations = 1,
    ReloadMessages = 2,
    AnnounceArrival = 3,
    WithdrawAnnouncements = 4,
    WithdrawAllAnnouncements = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reduction {
    writes: [Write; 4],
    pub effect: Effect,
}

impl Reduction {
    pub fn writes(&self) -> impl Iterator<Item = Write> + '_ {
        self.writes
            .iter()
            .copied()
            .filter(|write| *write != Write::NoWrite)
    }

    #[cfg(feature = "service-ffi")]
    pub(crate) fn slots(self) -> [u8; 4] {
        self.writes.map(|write| write as u8)
    }

    fn one(write: Write) -> Self {
        Self::writes_and_effect(write, Write::NoWrite, Effect::NoEffect)
    }

    fn progress(write: Write) -> Self {
        Self::writes_and_effect(write, Write::ClearLastError, Effect::NoEffect)
    }

    fn writes_and_effect(first: Write, second: Write, effect: Effect) -> Self {
        Self {
            writes: [first, second, Write::NoWrite, Write::NoWrite],
            effect,
        }
    }
}

pub fn reduce(event: Event) -> Reduction {
    use Effect::{
        AnnounceArrival, NoEffect, ReloadConversations, ReloadMessages, WithdrawAllAnnouncements,
        WithdrawAnnouncements,
    };
    use Write::*;

    match event {
        Event::Unknown
        | Event::MessageStarChanged
        | Event::UnsentMessagesChanged
        | Event::ConversationSectionsChanged => Reduction::one(NoWrite),
        Event::ConnectionStateChanged(state) => match state {
            ConnectionState::Connecting
            | ConnectionState::Connected
            | ConnectionState::Reconnecting => Reduction::progress(SetConnectionState),
            ConnectionState::Idle | ConnectionState::Disconnected | ConnectionState::Unknown => {
                Reduction::one(SetConnectionState)
            }
        },
        Event::SelfIdentified => Reduction {
            writes: [SetLocalMember, UpsertMembers, ClearLastError, NoWrite],
            effect: NoEffect,
        },
        Event::ConversationsChanged => Reduction::progress(ReplaceConversations),
        Event::ConversationUpdated => Reduction::progress(UpsertConversation),
        Event::MeetingMetadataChanged => Reduction::one(SetMeetingMetadata),
        Event::MeetingMetadataLoadingChanged => Reduction::one(SetMeetingMetadataLoading),
        Event::ConversationRemoved => Reduction::writes_and_effect(
            RemoveConversation,
            ClearLastError,
            WithdrawAllAnnouncements,
        ),
        Event::ConversationUnreadMarkChanged => Reduction::progress(SetConversationUnreadMark),
        Event::ConversationNotificationSettingsChanged => {
            Reduction::progress(SetConversationNotificationSettings)
        }
        Event::MessageReceived {
            reply,
            deleted,
            pinned,
        } => Reduction {
            writes: [
                UpsertMessageKeepingReactions,
                if reply || deleted {
                    NoWrite
                } else {
                    MarkUnread
                },
                if pinned {
                    InvalidateMessagePins
                } else {
                    NoWrite
                },
                ClearLastError,
            ],
            effect: AnnounceArrival,
        },
        Event::MessageUpdated | Event::MessageDeleted => Reduction {
            writes: [
                if event == Event::MessageUpdated {
                    UpsertMessageKeepingReactions
                } else {
                    MarkMessageDeleted
                },
                InvalidateMessagePins,
                ClearLastError,
                NoWrite,
            ],
            effect: NoEffect,
        },
        Event::MessagePinsChanged => Reduction::one(InvalidateMessagePins),
        Event::MessagePinsLoaded => Reduction::one(ReplaceMessagePins),
        Event::HistoryLoaded {
            keeps_reactions,
            complete,
            scoped_to_thread,
        } => Reduction::writes_and_effect(
            if keeps_reactions {
                UpsertHistoryKeepingReactions
            } else {
                UpsertHistory
            },
            if complete && scoped_to_thread {
                ReconcileThread
            } else {
                NoWrite
            },
            NoEffect,
        ),
        Event::MentionBackfillChanged => Reduction::one(SetMentionBackfill),
        Event::ReactionChanged => Reduction::progress(SetReactions),
        Event::ScopedTypingChanged => Reduction::one(SetScopedTyping),
        Event::ReadReceiptsChanged => Reduction::one(SetReadReceipts),
        Event::TypingChanged => Reduction::progress(SetTyping),
        Event::ReadStateChanged => {
            Reduction::writes_and_effect(SetReadState, ClearLastError, WithdrawAnnouncements)
        }
        Event::MembersChanged => Reduction {
            writes: [UpsertMembers, SetMembership, ClearLastError, NoWrite],
            effect: NoEffect,
        },
        Event::MembersResolved => Reduction::progress(UpsertMembers),
        Event::PresenceChanged => Reduction::progress(SetPresence),
        Event::StatusChanged => Reduction::progress(SetStatus),
        Event::CalendarChanged => Reduction::progress(SetCalendar),
        Event::AvailabilityChanged => Reduction::progress(SetAvailability),
        Event::ThreadChanged { recognized } => {
            if recognized {
                Reduction::progress(ApplyThreadChange)
            } else {
                Reduction::one(ClearLastError)
            }
        }
        Event::UnreadThreadsChanged => Reduction::progress(SetUnreadThreads),
        Event::Gap { conversation } => Reduction::writes_and_effect(
            NoWrite,
            NoWrite,
            if conversation {
                ReloadMessages
            } else {
                ReloadConversations
            },
        ),
        Event::ConversationClassified => Reduction::one(ClassifyConversation),
        Event::HistoryInvalidated => Reduction::one(InvalidateReplicaHistory),
        Event::ConversationHistoryInvalidated => Reduction::one(InvalidateConversationHistory),
        Event::ResourceSyncChanged => Reduction::one(SetResourceSyncStatus),
        Event::BackendError => Reduction::one(SetLastError),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writes_are(event: Event, expected: &[Write], effect: Effect) {
        let plan = reduce(event);
        assert!(plan.writes().eq(expected.iter().copied()));
        assert_eq!(plan.effect, effect);
    }

    #[test]
    fn arrivals_keep_pin_and_unread_decisions_independent() {
        use Write::*;
        for reply in [false, true] {
            for deleted in [false, true] {
                for pinned in [false, true] {
                    let event = Event::MessageReceived {
                        reply,
                        deleted,
                        pinned,
                    };
                    let plan = reduce(event);
                    let unread = (!reply && !deleted).then_some(MarkUnread);
                    let pin = pinned.then_some(InvalidateMessagePins);
                    assert!(
                        plan.writes()
                            .eq(core::iter::once(UpsertMessageKeepingReactions)
                                .chain(unread)
                                .chain(pin)
                                .chain([ClearLastError]))
                    );
                    assert_eq!(plan.effect, Effect::AnnounceArrival);
                }
            }
        }
    }

    #[test]
    fn only_complete_thread_history_reconciles_after_upserts() {
        use Write::*;
        for keeps_reactions in [false, true] {
            for complete in [false, true] {
                for scoped_to_thread in [false, true] {
                    let plan = reduce(Event::HistoryLoaded {
                        keeps_reactions,
                        complete,
                        scoped_to_thread,
                    });
                    let first = if keeps_reactions {
                        UpsertHistoryKeepingReactions
                    } else {
                        UpsertHistory
                    };
                    let reconcile = (complete && scoped_to_thread).then_some(ReconcileThread);
                    assert!(plan.writes().eq(core::iter::once(first).chain(reconcile)));
                    assert_eq!(plan.effect, Effect::NoEffect);
                }
            }
        }
    }

    #[test]
    fn only_recovery_progress_clears_a_connection_error() {
        use Write::*;
        for state in [
            ConnectionState::Idle,
            ConnectionState::Disconnected,
            ConnectionState::Unknown,
        ] {
            writes_are(
                Event::ConnectionStateChanged(state),
                &[SetConnectionState],
                Effect::NoEffect,
            );
        }
        for state in [
            ConnectionState::Connecting,
            ConnectionState::Connected,
            ConnectionState::Reconnecting,
        ] {
            writes_are(
                Event::ConnectionStateChanged(state),
                &[SetConnectionState, ClearLastError],
                Effect::NoEffect,
            );
        }
        writes_are(
            Event::ThreadChanged { recognized: false },
            &[ClearLastError],
            Effect::NoEffect,
        );
        writes_are(Event::Unknown, &[], Effect::NoEffect);
    }

    #[test]
    fn destructive_projection_and_gap_effects_keep_their_scope() {
        writes_are(
            Event::ConversationRemoved,
            &[Write::RemoveConversation, Write::ClearLastError],
            Effect::WithdrawAllAnnouncements,
        );
        writes_are(
            Event::ReadStateChanged,
            &[Write::SetReadState, Write::ClearLastError],
            Effect::WithdrawAnnouncements,
        );
        writes_are(
            Event::Gap { conversation: true },
            &[],
            Effect::ReloadMessages,
        );
        writes_are(
            Event::Gap {
                conversation: false,
            },
            &[],
            Effect::ReloadConversations,
        );
    }
}
