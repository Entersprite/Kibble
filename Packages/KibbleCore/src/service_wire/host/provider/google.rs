//! Translate native Google WebChannel deliveries at the trusted provider edge.

mod activity;
#[cfg(feature = "provider-http")]
pub(in crate::service_wire::host) mod attachment;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod blocked;
mod call_message;
mod cards;
mod cursor;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod device_activity;
#[cfg(feature = "provider-http")]
mod directory;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod directory_query;
#[cfg(feature = "provider-http")]
pub(in crate::service_wire::host) mod download;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod drafts;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod history;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod history_refill;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod label_requests;
#[cfg(feature = "service-runtime")]
mod labels;
#[cfg(feature = "provider-http")]
mod live;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod management;
mod message_read;
mod message_reference;
mod own_forward;
#[cfg(feature = "provider-http")]
pub(in crate::service_wire::host) mod own_status;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod people;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod presence;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod profiles;
mod proto;
#[cfg(feature = "service-runtime")]
mod read_writes;
#[cfg(feature = "provider-http")]
mod recovery;
mod rich_message;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod roster;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod scheduled;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod search;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod stars;
#[cfg(feature = "provider-http")]
mod startup;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod thread_follow;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod typing;
mod unsent;
mod web_url;
#[cfg(feature = "provider-http")]
mod writes;

#[cfg(feature = "provider-http")]
pub use attachment::{GoogleAttachmentError, GoogleStagedUpload};
use cursor::{Cursor, CursorError, RecoveredRevisions, Scope};
#[cfg(feature = "provider-http")]
pub use download::{GoogleAttachmentDownload, GoogleDownloadError};
#[cfg(feature = "provider-http")]
pub use live::{GoogleLiveError, GoogleLiveSession};
use message_read::ReadScope;
pub use message_read::{GoogleMessageRead, GoogleMessageReadback, GoogleReadError};
use own_forward::OwnEchoes;
pub(in crate::service_wire::host) use own_forward::OwnForwards;
#[cfg(feature = "provider-http")]
pub use recovery::{GoogleRecoveryError, GoogleRecoveryTarget};
#[cfg(feature = "provider-http")]
pub use startup::GoogleStartupError;
#[cfg(feature = "provider-http")]
pub use writes::GoogleSubmitError;

use super::{ControlHost, ProviderCommit, ProviderDelivery, ProviderHandle, ProviderIngressError};
use crate::{
    channel_host::Array,
    pblite::{Fields, Value},
    provider_batch::{self, Checkpoints},
    service_wire::{encode_deadline, host::records::equivalent, value},
    storage::Error,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value as Json, json};
use std::{format, string::String, sync::Arc, vec::Vec};

#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) fn subscription_event(conversation: &str) -> Option<String> {
    let (field, _, id) = message_read::group(conversation)?;
    let mut group = std::vec![Json::Null; field as usize];
    group[field as usize - 1] = json!([id]);
    serde_json::to_string(&json!([
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        [[group]]
    ]))
    .ok()
}

#[cfg(feature = "provider-http")]
fn member_lookup<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<u8> {
    use prost_reflect::{Value as Wire, prost::Message};
    let members = ids
        .map(|id| {
            let user = proto::build("UserId", [(1, Wire::String(id.into()))]);
            Wire::Message(proto::build("MemberId", [(1, Wire::Message(user))]))
        })
        .collect();
    proto::build(
        "GetMembersRequest",
        [
            (1, Wire::List(members)),
            (100, Wire::Message(recovery::build_header())),
        ],
    )
    .encode_to_vec()
}

const BODY_MEMBERS: &[usize] = &[
    3, 4, 5, 6, 7, 10, 14, 17, 18, 22, 23, 26, 33, 46, 56, 57, 58, 64, 67,
];

enum DecodedEvent {
    Canonical(Json),
    Read {
        request: GoogleMessageRead,
        new_message: bool,
    },
}

impl DecodedEvent {
    fn mapped_conversation(&self) -> Option<&str> {
        match self {
            Self::Read { request, .. } => Some(request.conversation()),
            Self::Canonical(event) => {
                if event["type"].as_str()?.starts_with("googlechat.") {
                    return None;
                }
                event["conversationID"]
                    .as_str()
                    .or_else(|| event["message"]["conversationID"].as_str())
                    .or_else(|| event["activity"]["conversationID"].as_str())
                    .or_else(|| event["address"]["conversation"].as_str())
                    .or_else(|| event["change"]["address"]["conversation"].as_str())
            }
        }
    }

    fn revision_conversation(&self) -> Option<&str> {
        if matches!(self, Self::Canonical(event) if matches!(event["type"].as_str(), Some("scopedTypingChanged" | "readReceiptsChanged")))
        {
            return None;
        }
        self.mapped_conversation()
    }
}

enum EnvelopeRevision {
    User(i64),
    Group(i64),
}

impl EnvelopeRevision {
    fn read(event: &Value<'_>) -> Option<Self> {
        let timestamp = |field| {
            event
                .envelope_field(field)?
                .envelope_field(1)?
                .integer()
                .filter(|revision| *revision > 0)
        };
        timestamp(7)
            .map(Self::Group)
            .or_else(|| timestamp(6).map(Self::User))
    }

    fn scoped<'a>(&self, events: &'a [DecodedEvent]) -> Option<(Scope<'a>, i64)> {
        match *self {
            Self::User(revision) => Some((Scope::User, revision)),
            Self::Group(revision) => {
                let mut conversations = events
                    .iter()
                    .filter_map(DecodedEvent::revision_conversation);
                let id = conversations.next()?;
                conversations
                    .all(|other| equivalent(id, other))
                    .then_some((Scope::Group(id), revision))
            }
        }
    }
}

struct ChannelDelivery {
    checkpoint: Option<Arc<[u8]>>,
    updated_checkpoint: Option<Vec<u8>>,
    events: Vec<DecodedEvent>,
}

impl ChannelDelivery {
    fn reads(&self) -> impl Iterator<Item = &GoogleMessageRead> {
        self.events.iter().filter_map(|event| match event {
            DecodedEvent::Canonical(_) => None,
            DecodedEvent::Read { request, .. } => Some(request),
        })
    }

    fn encode(
        self,
        readbacks: Vec<GoogleMessageReadback>,
    ) -> Result<Vec<Vec<u8>>, ProviderIngressError> {
        let mut readbacks = readbacks.into_iter();
        let mut encoded = Vec::with_capacity(self.events.len());
        let mut total = 0usize;
        for event in self.events {
            let event = match event {
                DecodedEvent::Canonical(event) => event,
                DecodedEvent::Read {
                    request,
                    new_message,
                } => {
                    let mut event = readbacks
                        .next()
                        .filter(|readback| readback.request == request)
                        .ok_or(ProviderIngressError::UnsupportedEvent)?
                        .event;
                    if new_message {
                        event["type"] = json!("messageReceived");
                    }
                    event
                }
            };
            let bytes = serde_json::to_vec(&event).map_err(|_| Error::Codec)?;
            total = total.saturating_add(bytes.len());
            if !provider_batch::fits_projection(total) {
                return Err(Error::FrameTooLarge.into());
            }
            encoded.push(bytes);
        }
        if readbacks.next().is_some() {
            return Err(ProviderIngressError::UnsupportedEvent);
        }
        Ok(encoded)
    }
}

impl ControlHost {
    /// The caller supplies one already-validated receive prefix and returns
    /// success to the channel only when the events and applicable revisions
    /// commit. A live delivery cannot establish a recovery baseline.
    pub fn commit_google_channel(
        &mut self,
        handle: &ProviderHandle,
        id: &str,
        arrays: &[Array<'_>],
        now: DateTime<Utc>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        self.commit_google_channel_with_readbacks(handle, id, arrays, Vec::new(), now)
    }

    /// Collect the addressed reads that must complete before acknowledging
    /// this prefix. Perform effects outside the transaction and keep the
    /// original receive time when committing the resolved prefix.
    pub fn google_channel_reads(
        &mut self,
        handle: &ProviderHandle,
        id: &str,
        arrays: &[Array<'_>],
        now: DateTime<Utc>,
    ) -> Result<Vec<GoogleMessageRead>, ProviderIngressError> {
        Ok(self
            .decode_google_channel(handle, id, arrays, now, &RecoveredRevisions::default())?
            .reads()
            .cloned()
            .collect())
    }

    /// Replace the read-dependent bodies in this exact receive prefix with
    /// validated provider observations before committing any of its events.
    pub fn commit_google_channel_with_readbacks(
        &mut self,
        handle: &ProviderHandle,
        id: &str,
        arrays: &[Array<'_>],
        readbacks: Vec<GoogleMessageReadback>,
        now: DateTime<Utc>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        let delivery =
            self.decode_google_channel(handle, id, arrays, now, &RecoveredRevisions::default())?;
        self.commit_google_delivery(handle, id, delivery, readbacks, now)
    }

    fn commit_google_delivery(
        &mut self,
        handle: &ProviderHandle,
        id: &str,
        mut delivery: ChannelDelivery,
        readbacks: Vec<GoogleMessageReadback>,
        now: DateTime<Utc>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        let checkpoint = delivery.checkpoint.take();
        let updated = delivery.updated_checkpoint.take();
        let encoded = delivery.encode(readbacks)?;
        let events: Vec<_> = encoded.iter().map(Vec::as_slice).collect();
        self.commit_provider(
            handle,
            &ProviderDelivery {
                id,
                events: &events,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: updated.as_deref().or(checkpoint.as_deref()),
                is_live: true,
            },
            now,
        )
    }

    fn decode_google_channel(
        &mut self,
        handle: &ProviderHandle,
        id: &str,
        arrays: &[Array<'_>],
        now: DateTime<Utc>,
        recovered: &RecoveredRevisions,
    ) -> Result<ChannelDelivery, ProviderIngressError> {
        let checkpoint: Option<Arc<[u8]>> = self.provider_checkpoint(handle)?.map(Arc::from);
        let checkpoint_size = checkpoint.as_deref().map_or(0, <[u8]>::len);
        let bounds = Checkpoints {
            previous_bytes: checkpoint_size,
            next_bytes: checkpoint_size,
        };
        let bytes = arrays.iter().fold(0usize, |total, array| {
            total.saturating_add(array.json.len())
        });
        if !provider_batch::accepts_ingress(arrays.len(), 0, 0, bounds)
            || !provider_batch::accepts_storage(id.len(), 0, bounds)
            || !provider_batch::fits_projection(bytes)
        {
            return Err(Error::FrameTooLarge.into());
        }
        let mut events = Vec::new();
        let mut revisions = Vec::new();
        let delivery = Arc::from(id);
        let (account, binding) = self.provider_binding(handle)?;
        let echoes = OwnEchoes {
            member: &account.self_id,
            forwards: &binding.own_forwards,
        };
        for array in arrays {
            let start = events.len();
            let revision = decode(array.json, now, echoes, |mut event| {
                if !provider_batch::accepts_ingress(events.len() + 1, 0, 0, bounds) {
                    return Err(Error::FrameTooLarge.into());
                }
                if let DecodedEvent::Read { request, .. } = &mut event {
                    request.bind(ReadScope {
                        provider: handle.ticket,
                        delivery: Arc::clone(&delivery),
                        aid: array.aid,
                        position: events.len(),
                        checkpoint: checkpoint.clone(),
                    });
                }
                events.push(event);
                Ok(())
            })?;
            if let Some(revision) = revision {
                if !recovered.is_empty()
                    && revision
                        .scoped(&events[start..])
                        .is_some_and(|(scope, value)| recovered.includes(scope, value))
                {
                    events.truncate(start);
                    continue;
                }
                revisions.push((revision, start..events.len()));
            }
        }
        let updated_checkpoint = self.updated_live_checkpoint(
            handle,
            checkpoint.as_deref(),
            revisions
                .iter()
                .filter_map(|(revision, range)| revision.scoped(&events[range.clone()])),
        )?;
        let updated_bounds = Checkpoints {
            previous_bytes: checkpoint_size,
            next_bytes: updated_checkpoint
                .as_ref()
                .map_or(checkpoint_size, Vec::len),
        };
        if !provider_batch::accepts_storage(id.len(), events.len(), updated_bounds) {
            return Err(Error::FrameTooLarge.into());
        }
        Ok(ChannelDelivery {
            checkpoint,
            updated_checkpoint,
            events,
        })
    }

    fn updated_live_checkpoint<'a>(
        &mut self,
        handle: &ProviderHandle,
        checkpoint: Option<&[u8]>,
        mut revisions: impl Iterator<Item = (Scope<'a>, i64)>,
    ) -> Result<Option<Vec<u8>>, ProviderIngressError> {
        let (Some(bytes), Some((scope, revision))) = (checkpoint, revisions.next()) else {
            return Ok(None);
        };
        let (account, _) = self.provider_binding(handle)?;
        let mut cursor = match Cursor::read(Some(bytes), &account.self_id) {
            Ok(cursor) => cursor,
            Err(CursorError::MissingBaseline) => return Ok(None),
            Err(CursorError::Invalid | CursorError::AccountMismatch) => {
                return Err(Error::ResynchronizationRequired.into());
            }
        };
        let mut changed = cursor.advance(scope, revision);
        for (scope, revision) in revisions {
            changed |= cursor.advance(scope, revision);
        }
        if changed {
            return cursor
                .encode()
                .map(Some)
                .map_err(|_| Error::FrameTooLarge.into());
        }
        Ok(None)
    }
}

fn decode(
    raw: &[u8],
    now: DateTime<Utc>,
    echoes: OwnEchoes<'_>,
    mut emit: impl FnMut(DecodedEvent) -> Result<(), ProviderIngressError>,
) -> Result<Option<EnvelopeRevision>, ProviderIngressError> {
    let payload = Value::parse(raw).map_err(|_| Error::Codec)?;
    let Some(event) = first_array(&payload).and_then(first_array) else {
        return Ok(None);
    };
    if event.array().is_none() {
        return Ok(None);
    }
    if let Some(primary) = event.envelope_field(4) {
        let tag = type_tag(primary).or_else(|| event.envelope_field(3).and_then(Value::number));
        translate(primary, tag, now, echoes, &mut emit)?;
    }
    if let Some(bodies) = event.envelope_field(8).and_then(Value::array) {
        for body in bodies {
            translate(body, type_tag(body), now, echoes, &mut emit)?;
        }
    }
    Ok(EnvelopeRevision::read(event))
}

fn first_array<'p, 'a>(value: &'p Value<'a>) -> Option<&'p Value<'a>> {
    value.array()?.first()
}

fn type_tag(body: &Value<'_>) -> Option<i64> {
    if let Some(items) = body.array() {
        items.get(11).and_then(Value::number).or_else(|| {
            items
                .iter()
                .find_map(|item| item.member("12").and_then(Value::number))
        })
    } else {
        body.member("12").and_then(Value::number)
    }
}

fn translate(
    body: &Value<'_>,
    tag: Option<i64>,
    now: DateTime<Utc>,
    echoes: OwnEchoes<'_>,
    mut emit: impl FnMut(DecodedEvent) -> Result<(), ProviderIngressError>,
) -> Result<(), ProviderIngressError> {
    let mapped = match tag {
        Some(3) => selected(body, 3).and_then(|payload| read_state(&payload)),
        Some(6 | 7) => {
            let message = selected(body, 6).and_then(|payload| payload.nested(1));
            match message {
                Some(message) => {
                    let new_message = tag == Some(6);
                    let snapshot = echoes.snapshot(&message);
                    if let Some(request) = snapshot
                        .is_none()
                        .then(|| sparse_forward_read(&message))
                        .flatten()
                    {
                        return emit(DecodedEvent::Read {
                            request,
                            new_message,
                        });
                    }
                    let mut event = message_event(message, new_message)?;
                    if let (Some(event), Some(snapshot)) = (event.as_mut(), snapshot) {
                        let content = &mut event["message"]["content"];
                        if content.is_null() {
                            *content = json!({});
                        }
                        if let Some(content) = content
                            .as_object_mut()
                            .filter(|content| !content.contains_key("forwarded"))
                        {
                            content.remove("quote");
                            content.insert("forwarded".into(), snapshot.clone());
                        }
                    }
                    event
                }
                None => None,
            }
        }
        Some(8) => selected(body, 18).and_then(|payload| deletion(&payload)),
        Some(4) => selected(body, 4).and_then(activity::topic_viewed),
        Some(9) => selected(body, 7).and_then(activity::topic_muted),
        Some(18) => selected(body, 17).and_then(|event| activity::notifications(event, now)),
        Some(24) => {
            let request = selected(body, 22)
                .and_then(|event| {
                    let address = event.nested(1)?;
                    let (id, conversation, thread) = message_address(&address)?;
                    GoogleMessageRead::reactions(&conversation, thread, id).ok()
                })
                .ok_or(ProviderIngressError::UnsupportedEvent)?;
            return emit(DecodedEvent::Read {
                request,
                new_message: false,
            });
        }
        Some(29) => selected(body, 26).and_then(activity::typing),
        Some(2 | 15 | 31) => {
            if tag != Some(31) {
                emit(DecodedEvent::Canonical(
                    json!({"type":"historyInvalidated"}),
                ))?;
            }
            Some(json!({"type":"resourceSyncChanged",
                "syncStatus":{"resource":"directory","phase":"catchingUp"}}))
        }
        Some(36) => selected(body, 33).and_then(activity::receipts),
        Some(53) => selected(body, 46).and_then(|payload| unread_threads(&payload)),
        Some(68 | 69) => {
            selected(body, 56).and_then(|payload| label_event(payload, tag == Some(68)))
        }
        Some(70 | 71) => selected(body, 57).and_then(section_placement_event),
        Some(72..=74) => {
            selected(body, 58).and_then(|payload| section_event(payload, tag == Some(73)))
        }
        Some(82) => selected(body, 64).and_then(activity::topic_metadata),
        Some(tag @ 87..=89) => Some(unsent::change_event(selected(body, 67), tag)),
        Some(16 | 32 | 37) => {
            let event = tag
                .and_then(|tag| activity::conversation_action(body, tag))
                .map(DecodedEvent::Canonical)
                .ok_or(ProviderIngressError::UnsupportedEvent)?;
            return emit(event);
        }
        _ => None,
    };
    let event = mapped.map_or_else(|| unknown(body, tag), Ok)?;
    emit(DecodedEvent::Canonical(event))
}

fn sparse_forward_read(message: &Fields<'_, '_>) -> Option<GoogleMessageRead> {
    let created = message.integer(3)?;
    if created <= 0
        || message.integer(8).unwrap_or_default() != 0
        || !rich_message::needs_forward_read(message)
    {
        return None;
    }
    let address = message.nested(1)?;
    let (id, conversation, thread) = message_address(&address)?;
    GoogleMessageRead::sparse_forward(&conversation, thread, id, created).ok()
}

fn selected<'p, 'a>(body: &'p Value<'a>, field: usize) -> Option<Fields<'p, 'a>> {
    let fields = if matches!(field, 26 | 33 | 56..=58) {
        Fields::with_dictionary(body)
    } else {
        Fields::new(body)
    };
    let (selected, payload) = fields.oneof(BODY_MEMBERS)?;
    (selected == field).then_some(payload)
}

fn label_event(payload: Fields<'_, '_>, applied: bool) -> Option<Json> {
    let (message, conversation, thread) = message_address(&payload.nested(1)?)?;
    match payload.nested(3)?.integer(1)? {
        1 if !thread.is_empty() => Some(star_event(&conversation, thread, message, applied)),
        2 => Some(json!({"type":"messagePinsChanged","conversationID":conversation})),
        _ => None,
    }
}

fn section_placement_event(payload: Fields<'_, '_>) -> Option<Json> {
    let label = payload.nested(2)?;
    (label.integer(1)? == 4 && valid_section_identifier(label.text(2)?)).then_some(())?;
    let conversation = conversation_id(&payload.nested(1)?)?;
    Some(json!({"type":"conversationSectionsChanged","conversationID":conversation}))
}

fn section_event(payload: Fields<'_, '_>, removed: bool) -> Option<Json> {
    let section = payload.nested(1)?.nested(1)?;
    let id = section.text(3)?;
    (section.integer(1)? == 3 && valid_section_identifier(id)).then_some(())?;
    Some(if removed {
        json!({"type":"conversationSectionsChanged","removedSectionID":id})
    } else {
        json!({"type":"conversationSectionsChanged"})
    })
}

fn valid_section_identifier(id: &str) -> bool {
    (1..=512).contains(&id.len()) && !id.contains('\0')
}

fn star_event(conversation: &str, thread: &str, message: &str, starred: bool) -> Json {
    json!({
        "type":"messageStarChanged",
        "address":{"conversation":conversation,"thread":thread,"message":message},
        "starred":starred
    })
}

fn read_state(payload: &Fields<'_, '_>) -> Option<Json> {
    let conversation = conversation_id(&payload.nested(1)?)?;
    let time = micros(payload.integer(2)?)?;
    Some(json!({
        "type": "readStateChanged", "conversationID": conversation, "lastReadAt": time, "unread": 0
    }))
}

fn unread_threads(payload: &Fields<'_, '_>) -> Option<Json> {
    let conversation = conversation_id(&payload.nested(1)?)?;
    Some(json!({
        "type": "unreadThreadsChanged", "conversationID": conversation, "hasUnread": payload.boolean(2)?
    }))
}

fn deletion(payload: &Fields<'_, '_>) -> Option<Json> {
    let address = payload.nested(1)?;
    let (id, conversation, _) = message_address(&address)?;
    Some(json!({"type": "messageDeleted", "id": id, "conversationID": conversation}))
}

fn message_event(
    message: Fields<'_, '_>,
    received: bool,
) -> Result<Option<Json>, ProviderIngressError> {
    let Some(message) = mapped_message(message, false)? else {
        return Ok(None);
    };
    let kind = if received {
        "messageReceived"
    } else {
        "messageUpdated"
    };
    Ok(Some(json!({"type": kind, "message": message})))
}

fn mapped_message(
    message: Fields<'_, '_>,
    search_hit: bool,
) -> Result<Option<Json>, ProviderIngressError> {
    let Some(address) = message.nested(1) else {
        return Ok(None);
    };
    let Some((id, conversation, topic)) = message_address(&address) else {
        return Ok(None);
    };
    let created_at = message.integer(3).unwrap_or_default();
    let deleted_at = message.integer(8).unwrap_or_default();
    let text = message.text(10).unwrap_or_default();
    if !search_hit && has_chat_link(text) {
        return Err(ProviderIngressError::UnsupportedEvent);
    }

    let Some(created) = micros(created_at) else {
        return Err(Error::Codec.into());
    };
    let mut mapped = json!({
        "id": id,
        "conversationID": conversation,
        "threadID": topic,
        "sender": message.nested(2).and_then(|user| user.nested(1)).and_then(|id| id.text(1)).unwrap_or_default(),
        "text": text,
        "createdAt": created,
        "isDeleted": deleted_at > 0,
    });
    rich_message::enrich(
        &message,
        text,
        &conversation,
        deleted_at,
        search_hit,
        &mut mapped,
    )?;
    if let Some(time) = message.integer(17) {
        mapped["editedAt"] = Json::String(micros(time).ok_or(Error::Codec)?);
    }
    if let Some(local_id) = message.text(14) {
        mapped["localID"] = json!(local_id);
    }
    if message
        .boolean(34)
        .unwrap_or(!topic.is_empty() && !super::super::records::equivalent(topic, id))
    {
        mapped["isReply"] = Json::Bool(true);
    }
    Ok(Some(mapped))
}

fn message_address<'p>(address: &Fields<'p, '_>) -> Option<(&'p str, String, &'p str)> {
    let id = address.text(2).filter(|id| !id.is_empty())?;
    let topic = message_topic(address)?;
    let conversation = conversation_id(&topic.nested(3)?)?;
    Some((id, conversation, topic.text(2).unwrap_or_default()))
}

fn message_topic<'p, 'a>(address: &Fields<'p, 'a>) -> Option<Fields<'p, 'a>> {
    let (_, topic) = address.nested(1)?.oneof(&[4])?;
    Some(topic)
}

fn has_chat_link(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains("https://chat.google.com/")
}

fn conversation_id(group: &Fields<'_, '_>) -> Option<String> {
    let (variant, inner) = group.oneof(&[1, 3])?;
    let id = inner.text(1).filter(|id| !id.is_empty())?;
    let prefix = if variant == 1 { "space" } else { "dm" };
    Some(format!("{prefix}/{id}"))
}

fn micros(microseconds: i64) -> Option<String> {
    encode_deadline(DateTime::<Utc>::from_timestamp_micros(microseconds)?).ok()
}

fn unknown(body: &Value<'_>, tag: Option<i64>) -> Result<Json, ProviderIngressError> {
    let payload =
        value::normalize(body.json().map_err(|_| Error::Codec)?).map_err(|_| Error::Codec)?;
    let mut fields = match payload {
        Json::Object(fields) => fields,
        value => {
            let mut fields = Map::new();
            fields.insert("payload".into(), value);
            fields
        }
    };
    let kind = tag.map_or_else(
        || "googlechat.eventType.untagged".into(),
        |tag| format!("googlechat.eventType.{tag}"),
    );
    fields.insert("type".into(), Json::String(kind));
    Ok(Json::Object(fields))
}
