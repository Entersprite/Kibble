use super::super::records;
use super::{
    ProviderIngressError, activity,
    fields::{self, Fields, equivalent, texts},
    media, message,
};
use crate::{
    reduction::{self, ConnectionState, Effect, Event, Write},
    runtime::{self, ProviderError, ProviderSignal},
    service_wire::{encode, value},
    storage::{ConversationWrite, Error, MemberClaim, MessageVersion, ProjectionState, Storage},
};
use serde_json::{Value, json, value::RawValue};
use std::{boxed::Box, string::String};

pub(super) struct PlannedEvent {
    value: Value,
    body: Box<RawValue>,
    kind: Event,
}

impl PlannedEvent {
    pub fn decode(bytes: &[u8], account_member: &str) -> Result<Self, ProviderIngressError> {
        let value = value::parse(bytes)
            .and_then(value::payload)
            .map_err(|_| Error::Codec)?;
        let fields = Fields::new(&value)?;
        let kind = classify(fields)?;
        let signal = match kind {
            Event::SelfIdentified => ProviderSignal::Identity {
                matches_account: records::equivalent(
                    fields.object("member")?.text("id")?,
                    account_member,
                ),
            },
            Event::BackendError => {
                ProviderSignal::BackendError(provider_error(fields.value("error")))
            }
            Event::ResourceSyncChanged => ProviderSignal::ResourceError(provider_error(
                fields.object("syncStatus")?.value("error"),
            )),
            _ => ProviderSignal::Event,
        };
        if !runtime::accepts_provider_signal(signal) {
            return Err(ProviderIngressError::AuthenticationLost);
        }
        let body = serde_json::value::to_raw_value(&value).map_err(|_| Error::Codec)?;
        Ok(Self { value, body, kind })
    }

    pub fn bytes(&self) -> &[u8] {
        self.body.get().as_bytes()
    }

    pub fn into_body(self) -> Box<RawValue> {
        self.body
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn profile_candidates(&self, mut enqueue: impl FnMut(&str)) {
        use crate::reduction::Event;
        let mut record = |id: &Value| {
            if let Some(id) = id.as_str().filter(|id| (1..=1024).contains(&id.len())) {
                enqueue(id);
            }
        };
        let mut message = |message: &Value| {
            for id in [
                &message["sender"],
                &message["content"]["quote"]["sender"],
                &message["content"]["forwarded"]["source"]["sender"],
            ] {
                record(id);
            }
        };
        let value = &self.value;
        match self.kind {
            Event::SelfIdentified => record(&value["member"]["id"]),
            Event::ConversationsChanged | Event::ConversationUpdated => {
                let rows = if self.kind == Event::ConversationsChanged {
                    value["conversations"]
                        .as_array()
                        .map_or(&[][..], |rows| rows.as_slice())
                } else {
                    core::slice::from_ref(&value["conversation"])
                };
                for row in rows {
                    if let Some(members) = row["members"].as_array() {
                        members.iter().for_each(&mut record);
                    }
                }
            }
            Event::MessageReceived { .. } | Event::MessageUpdated => {
                message(&value["message"]);
            }
            Event::HistoryLoaded { .. } => {
                if let Some(rows) = value["history"]["messages"].as_array() {
                    rows.iter().for_each(&mut message);
                }
            }
            Event::ScopedTypingChanged => record(&value["activity"]["member"]),
            Event::TypingChanged => record(&value["member"]),
            Event::ReadReceiptsChanged => {
                if let Some(positions) = value["activity"]["positions"].as_array() {
                    for position in positions {
                        record(&position["member"]);
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn history_demand(&self, demand: &mut super::google::history_refill::Demand) {
        match self.kind {
            Event::ConversationsChanged => demand.rescan(),
            Event::HistoryInvalidated => demand.invalidate_all(),
            Event::ConversationHistoryInvalidated => {
                if let Some(ids) = self.value["conversationIDs"].as_array() {
                    for id in ids.iter().filter_map(Value::as_str) {
                        demand.invalidate(id);
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn invalidates_directory(&self) -> bool {
        let status = &self.value["syncStatus"];
        self.kind == Event::ResourceSyncChanged
            && status["resource"] == "directory"
            && status["phase"] == "catchingUp"
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn changes_call_recipients(&self) -> bool {
        matches!(
            self.kind,
            Event::ConversationsChanged
                | Event::ConversationUpdated
                | Event::ConversationRemoved
                | Event::ConversationClassified
                | Event::MembersChanged
                | Event::MembersResolved
                | Event::SelfIdentified
        )
    }

    pub fn message_version(&self) -> Result<Option<(&str, MessageVersion)>, Error> {
        match self.kind {
            Event::MessageReceived { .. } | Event::MessageUpdated => {
                let message = Fields::new(&self.value)?.object("message")?;
                Ok(Some((message.text("id")?, message::version(message)?)))
            }
            _ => Ok(None),
        }
    }

    pub fn arrival_id(&self) -> Result<Option<&str>, Error> {
        if matches!(self.kind, Event::MessageReceived { .. }) {
            Ok(Some(
                Fields::new(&self.value)?.object("message")?.text("id")?,
            ))
        } else {
            Ok(None)
        }
    }

    pub fn survives_history_cutoff(&self, storage: &Storage<'_>) -> Result<bool, Error> {
        if matches!(
            self.kind,
            Event::MessageReceived { .. } | Event::MessageUpdated
        ) {
            let message = Fields::new(&self.value)?.object("message")?;
            return Ok(!storage.cleared_history(&message::identity(message)?)?);
        }
        Ok(true)
    }

    pub fn project(&self, storage: &mut Storage<'_>) -> Result<(), Error> {
        let fields = Fields::new(&self.value)?;
        let plan = reduction::reduce(self.kind);
        for write in plan.writes() {
            apply_write(storage, fields, write)?;
        }
        Ok(())
    }

    pub fn effects(
        &self,
        storage: &mut Storage<'_>,
        now: f64,
        live_new_arrival: bool,
    ) -> Result<(), Error> {
        let fields = Fields::new(&self.value)?;
        match self.kind {
            Event::SelfIdentified => {
                media::index_profile(
                    storage,
                    fields.object("member")?.text("id")?.as_bytes(),
                    true,
                    now,
                )?;
            }
            Event::MembersResolved | Event::MembersChanged => {
                for member in fields.array("members")? {
                    media::index_profile(
                        storage,
                        Fields::new(member)?.text("id")?.as_bytes(),
                        true,
                        now,
                    )?;
                }
            }
            Event::StatusChanged => {
                media::index_profile(storage, fields.text("member")?.as_bytes(), true, now)?
            }
            Event::ConversationUpdated | Event::ConversationClassified => {
                media::index_profile(
                    storage,
                    fields.object("conversation")?.text("id")?.as_bytes(),
                    false,
                    now,
                )?;
            }
            Event::ConversationsChanged => {
                storage.prune_orphan_media()?;
                for conversation in fields.array("conversations")? {
                    media::index_profile(
                        storage,
                        Fields::new(conversation)?.text("id")?.as_bytes(),
                        false,
                        now,
                    )?;
                }
            }
            Event::ConversationRemoved => {
                storage.remove_conversation_media(fields.text("conversationID")?.as_bytes())?
            }
            Event::HistoryInvalidated => storage.clear_message_media()?,
            Event::ConversationHistoryInvalidated => {
                let ids = fields.array("conversationIDs")?;
                if !ids.is_empty() {
                    storage.clear_message_media_for(texts(ids))?;
                }
            }
            Event::MessageReceived { .. } => {
                media::index_message(
                    storage,
                    fields.object("message")?.text("id")?.as_bytes(),
                    now,
                )?;
            }
            Event::MessageUpdated | Event::MessageDeleted => {
                let id = if self.kind == Event::MessageUpdated {
                    fields.object("message")?.text("id")?
                } else {
                    fields.text("id")?
                }
                .as_bytes();
                storage.remove_message_media(id, true)?;
                media::index_message(storage, id, now)?;
            }
            Event::HistoryLoaded { .. } => {
                let mut indexed = std::collections::BTreeSet::new();
                for message in fields.object("history")?.array("messages")? {
                    let id = Fields::new(message)?.text("id")?;
                    if indexed.insert(records::identity(id)) {
                        media::index_message(storage, id.as_bytes(), now)?;
                    }
                }
            }
            Event::ReactionChanged => {
                media::index_message(storage, fields.text("messageID")?.as_bytes(), now)?
            }
            _ => {}
        }
        storage.trim_media_catalog()?;
        match reduction::reduce(self.kind).effect {
            Effect::WithdrawAnnouncements => storage.append_notification(
                fields.text("conversationID")?.as_bytes(),
                None,
                fields.time("lastReadAt")?,
            )?,
            Effect::AnnounceArrival if live_new_arrival => {
                let message = fields.object("message")?;
                if !message.boolean("isDeleted")?.unwrap_or(false) {
                    storage.append_notification(
                        message.text("conversationID")?.as_bytes(),
                        Some(message.text("id")?.as_bytes()),
                        None,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn classify(fields: Fields<'_>) -> Result<Event, ProviderIngressError> {
    Ok(match fields.text("type")? {
        "connectionStateChanged" => {
            Event::ConnectionStateChanged(match fields.object("state")?.text("type")? {
                "idle" => ConnectionState::Idle,
                "connecting" => ConnectionState::Connecting,
                "connected" => ConnectionState::Connected,
                "reconnecting" => ConnectionState::Reconnecting,
                "disconnected" => ConnectionState::Disconnected,
                _ => ConnectionState::Unknown,
            })
        }
        "selfIdentified" => Event::SelfIdentified,
        "conversationsChanged" => Event::ConversationsChanged,
        "conversationUpdated" => Event::ConversationUpdated,
        "conversationClassified" => Event::ConversationClassified,
        "meetingMetadataChanged" => Event::MeetingMetadataChanged,
        "meetingMetadataLoadingChanged" => Event::MeetingMetadataLoadingChanged,
        "conversationRemoved" => Event::ConversationRemoved,
        "conversationUnreadMarkChanged" => Event::ConversationUnreadMarkChanged,
        "conversationNotificationSettingsChanged" => Event::ConversationNotificationSettingsChanged,
        "messagePinsChanged" => Event::MessagePinsChanged,
        "mentionBackfillChanged" => Event::MentionBackfillChanged,
        "typingChanged" => Event::TypingChanged,
        "scopedTypingChanged" => Event::ScopedTypingChanged,
        "readReceiptsChanged" => Event::ReadReceiptsChanged,
        "threadChanged" => Event::ThreadChanged {
            recognized: matches!(
                fields.object("change")?.text("type")?,
                "counted" | "read" | "markedUnread" | "followed"
            ),
        },
        "readStateChanged" => Event::ReadStateChanged,
        "membersChanged" => Event::MembersChanged,
        "membersResolved" => Event::MembersResolved,
        "presenceChanged" => Event::PresenceChanged,
        "statusChanged" => Event::StatusChanged,
        "calendarChanged" => Event::CalendarChanged,
        "availabilityChanged" => Event::AvailabilityChanged,
        "unreadThreadsChanged" => Event::UnreadThreadsChanged,
        "historyInvalidated" if fields.value("conversationIDs").is_some() => {
            Event::ConversationHistoryInvalidated
        }
        "historyInvalidated" => Event::HistoryInvalidated,
        "resourceSyncChanged" => Event::ResourceSyncChanged,
        "backendError" => Event::BackendError,
        "messageReceived" => {
            let message = fields.object("message")?;
            Event::MessageReceived {
                reply: message.boolean("isReply")?.unwrap_or(false),
                deleted: message.boolean("isDeleted")?.unwrap_or(false),
                pinned: message.optional_text("activity")? == Some("pinnedMessage"),
            }
        }
        "messageUpdated" => Event::MessageUpdated,
        "messageDeleted" => Event::MessageDeleted,
        "reactionChanged" => Event::ReactionChanged,
        "messagePinsLoaded" => Event::MessagePinsLoaded,
        "messageStarChanged" => Event::MessageStarChanged,
        "unsentMessagesChanged" => Event::UnsentMessagesChanged,
        "conversationSectionsChanged" => Event::ConversationSectionsChanged,
        "historyLoaded" => history_kind(fields.object("history")?)?,
        "gap" => return Err(ProviderIngressError::UnsupportedEvent),
        _ => Event::Unknown,
    })
}

fn history_kind(history: Fields<'_>) -> Result<Event, Error> {
    let complete = history.boolean("isComplete")?.unwrap_or(false);
    let keeps_reactions = history.boolean("keepsReactions")?.unwrap_or(false);
    let conversation = history.optional_text("conversationID")?;
    let thread = history.optional_text("threadID")?;
    if (complete && thread.is_none())
        || (thread.is_some() && conversation.is_none())
        || (conversation.is_none() && !keeps_reactions)
    {
        return Err(Error::Codec);
    }
    for value in history.array("messages")? {
        let message = Fields::new(value)?;
        let message_conversation = message.text("conversationID")?;
        let message_thread = message.text("threadID")?;
        if conversation.is_some_and(|id| !records::equivalent(id, message_conversation))
            || thread.is_some_and(|id| !records::equivalent(id, message_thread))
        {
            return Err(Error::Codec);
        }
    }
    Ok(Event::HistoryLoaded {
        keeps_reactions,
        complete,
        scoped_to_thread: thread.is_some(),
    })
}

fn provider_error(value: Option<&Value>) -> ProviderError {
    match value
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
    {
        Some("notAuthenticated") => ProviderError::NotAuthenticated,
        Some("sessionExpired") => ProviderError::SessionExpired,
        _ => ProviderError::Other,
    }
}

fn apply_write(storage: &mut Storage<'_>, fields: Fields<'_>, write: Write) -> Result<(), Error> {
    let conversation = || fields.text("conversationID").map(str::as_bytes);
    let member = || fields.text("member").map(str::as_bytes);
    let state_value = |key| fields.json(key)?.ok_or(Error::Codec);
    match write {
        Write::SetConnectionState => {
            storage.write_projection_state(ProjectionState::Connection(&state_value("state")?))
        }
        Write::SetLocalMember => storage.write_projection_state(ProjectionState::LocalMember(
            fields.object("member")?.text("id")?.as_bytes(),
        )),
        Write::UpsertMembers => {
            if fields.text("type")? == "selfIdentified" {
                fields::upsert_member(storage, fields.object("member")?)?;
            } else {
                for member in fields.array("members")? {
                    fields::upsert_member(storage, Fields::new(member)?)?;
                }
            }
            Ok(())
        }
        Write::ReplaceConversations => {
            let rows = fields.array("conversations")?;
            storage.retain_conversations(
                rows.iter()
                    .map(|row| Ok(Fields::new(row)?.text("id")?.as_bytes())),
            )?;
            for row in rows {
                fields::write_conversation(
                    storage,
                    Fields::new(row)?,
                    ConversationWrite::Snapshot,
                )?;
            }
            Ok(())
        }
        Write::UpsertConversation | Write::ClassifyConversation => fields::write_conversation(
            storage,
            fields.object("conversation")?,
            if write == Write::UpsertConversation {
                ConversationWrite::Snapshot
            } else {
                ConversationWrite::Classification
            },
        ),
        Write::SetMembership => {
            let identities = fields
                .array("members")?
                .iter()
                .map(|member| Ok(Fields::new(member)?.text("id")?.as_bytes()));
            storage.replace_membership(conversation()?, identities, equivalent)
        }
        Write::SetPresence => storage.set_member_claim(
            member()?,
            MemberClaim::Presence {
                value: fields.text("presence")?.as_bytes(),
                dnd_until: fields.time("doNotDisturbUntil")?,
            },
        ),
        Write::SetStatus => storage.set_member_claim(
            member()?,
            MemberClaim::Status(fields.json("status")?.as_deref()),
        ),
        Write::SetCalendar => storage.set_member_claim(
            member()?,
            MemberClaim::Calendar(fields.json("schedule")?.as_deref()),
        ),
        Write::SetAvailability => storage
            .write_projection_state(ProjectionState::Availability(&state_value("availability")?)),
        Write::SetMeetingMetadata => storage.set_meeting_metadata(
            conversation()?,
            b"meetChat",
            fields.json("meeting")?.as_deref(),
        ),
        Write::SetMeetingMetadataLoading => storage.write_projection_state(
            ProjectionState::MeetingLoading(fields.boolean("isLoading")?.ok_or(Error::Codec)?),
        ),
        Write::RemoveConversation => {
            storage.remove_conversation(conversation()?, fields.time("historyBefore")?)
        }
        Write::SetConversationUnreadMark => {
            storage.set_conversation_unread_mark(conversation()?, fields.time("at")?)
        }
        Write::SetConversationNotificationSettings => storage.set_conversation_notifications(
            conversation()?,
            fields
                .optional_text("notificationLevel")?
                .map(str::as_bytes),
            fields.boolean("muted")?,
            fields.time("muteUntil")?,
        ),
        Write::SetReadState => storage.set_read_state(
            conversation()?,
            fields.time("lastReadAt")?.ok_or(Error::Codec)?,
            fields.integer("unread")?.ok_or(Error::Codec)?,
        ),
        Write::SetUnreadThreads => storage.set_unread_threads(
            conversation()?,
            fields.boolean("hasUnread")?.ok_or(Error::Codec)?,
        ),
        Write::SetTyping => storage.set_typing(
            conversation()?,
            member()?,
            fields.boolean("isTyping")?.ok_or(Error::Codec)?,
        ),
        Write::SetScopedTyping => activity::set_typing(storage, fields.object("activity")?),
        Write::SetReadReceipts => activity::set_receipts(storage, fields.object("activity")?),
        Write::ApplyThreadChange => activity::apply_thread_change(storage, fields),
        Write::UpsertMessageKeepingReactions => {
            message::upsert(storage, fields.object("message")?, true)
        }
        Write::MarkUnread => {
            let row = fields.object("message")?;
            let id = message::identity(row)?;
            storage.mark_unread(
                id.conversation,
                row.text("sender")?.as_bytes(),
                id.created_at,
                equivalent,
            )
        }
        Write::MarkMessageDeleted => storage.tombstone_message(fields.text("id")?.as_bytes()),
        Write::SetReactions => message::set_reactions(
            storage,
            fields.text("messageID")?.as_bytes(),
            fields.array("reactions")?,
        ),
        Write::InvalidateMessagePins => {
            let scope = match fields.text("type")? {
                "messageReceived" | "messageUpdated" => fields.object("message")?,
                _ => fields,
            };
            storage.invalidate_pins(scope.text("conversationID")?.as_bytes())
        }
        Write::ReplaceMessagePins => storage.replace_pins(conversation()?, &state_value("pins")?),
        Write::UpsertHistory | Write::UpsertHistoryKeepingReactions => {
            for row in fields.object("history")?.array("messages")? {
                message::upsert(
                    storage,
                    Fields::new(row)?,
                    write == Write::UpsertHistoryKeepingReactions,
                )?;
            }
            Ok(())
        }
        Write::ReconcileThread => {
            let history = fields.object("history")?;
            let keep = history
                .array("messages")?
                .iter()
                .map(|message| Ok(Fields::new(message)?.text("id")?.as_bytes()));
            storage.reconcile_thread(
                history.text("conversationID")?.as_bytes(),
                history.text("threadID")?.as_bytes(),
                keep,
            )
        }
        Write::SetMentionBackfill => {
            let status = fields.object("backfill")?;
            storage.write_projection_state(ProjectionState::MentionBackfill {
                running: status.boolean("running")?.ok_or(Error::Codec)?,
                failed: status.integer("failedConversations")?.ok_or(Error::Codec)?,
            })
        }
        Write::InvalidateReplicaHistory => storage.invalidate_replica_history(),
        Write::InvalidateConversationHistory => {
            storage.invalidate_conversation_history(texts(fields.array("conversationIDs")?))
        }
        Write::SetResourceSyncStatus => {
            let status = fields.object("syncStatus")?;
            let key = encode(&json!([
                status.text("resource")?,
                status.optional_text("conversationID")?
            ]))
            .map_err(|_| Error::Codec)?;
            // The deployed key uses Foundation's default JSON slash escaping.
            let key = String::from_utf8(key)
                .map_err(|_| Error::Codec)?
                .replace('/', "\\/");
            let stored = (status.text("phase")? != "ready")
                .then(|| state_value("syncStatus"))
                .transpose()?;
            storage.write_projection_state(ProjectionState::ResourceSync {
                key: key.as_bytes(),
                value: stored.as_deref(),
            })
        }
        Write::SetLastError => {
            storage.write_projection_state(ProjectionState::LastError(Some(&state_value("error")?)))
        }
        Write::ClearLastError => storage.write_projection_state(ProjectionState::LastError(None)),
        _ => Err(Error::IncompatibleVersion),
    }
}
