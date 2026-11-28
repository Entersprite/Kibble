use super::super::{
    GoogleLiveSession,
    device_activity::ActivityLink,
    labels::Requests,
    message_address, message_reference, proto,
    recovery::build_header,
    rich_message::annotation_content,
    writes::{group_id, topic_id},
};
use super::{Address, identifier, record_id};
use crate::{
    channel_host::Ticket,
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{
        EventCursor, OperationFailure, encode_deadline,
        host::{
            Binding, ControlHost, ProviderHandle, journal,
            provider::{commands::storage_failure, query::unchanged_since},
            records::{equivalent, identity},
            refusal,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, string::String, vec, vec::Vec};
use tokio::sync::watch;

const PAGE_SIZE: usize = 30;

#[derive(Clone, Copy)]
pub(in crate::service_wire::host::provider::google) enum Collection<'a> {
    Drafts(Option<&'a Address>),
    Scheduled(Option<&'a str>),
}

impl Collection<'_> {
    fn contains(&self, address: &Value) -> bool {
        match self {
            Self::Drafts(Some(target)) => target.matches(address),
            Self::Scheduled(Some(target)) => address["conversation"]
                .as_str()
                .is_some_and(|id| equivalent(id, target)),
            _ => true,
        }
    }

    fn conversation(&self) -> Option<&str> {
        match self {
            Self::Drafts(address) => address.map(|address| address.conversation.as_str()),
            Self::Scheduled(group) => *group,
        }
    }

    fn kind(&self) -> i32 {
        match self {
            Self::Drafts(_) => 2,
            Self::Scheduled(_) => 1,
        }
    }

    fn flag(&self) -> &'static str {
        match self {
            Self::Drafts(_) => "drafts",
            Self::Scheduled(_) => "scheduled",
        }
    }

    pub fn decoding(&self) -> OperationFailure {
        let message = match self {
            Self::Drafts(_) => "The provider returned invalid draft data.",
            Self::Scheduled(_) => "The provider returned invalid scheduled message data.",
        };
        OperationFailure {
            code: "providerFailure".into(),
            details: Some(json!({"type":"decoding","message":message})),
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::service_wire::host::provider::google) struct Scope<'a> {
    pub provider: &'a ProviderHandle,
    pub channel: Ticket,
    pub collection: Collection<'a>,
}

impl Scope<'_> {
    pub fn connection(
        &self,
        session: &GoogleLiveSession<'_>,
    ) -> Result<watch::Receiver<Option<ActivityLink>>, OperationFailure> {
        let mut host = session.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?
            .runtime
            .as_ref()
            .map(|status| status.channel_changes())
            .ok_or_else(overloaded)
    }

    pub fn binding<'a>(
        &self,
        host: &'a mut ControlHost,
    ) -> Result<&'a mut Binding, OperationFailure> {
        let (_, binding) = host
            .provider_binding(self.provider)
            .map_err(|_| overloaded())?;
        if binding
            .runtime
            .as_ref()
            .and_then(|status| status.channel_changes().borrow().map(|link| link.channel))
            != Some(self.channel)
        {
            return Err(overloaded());
        }
        Ok(binding)
    }

    pub fn checkpoint(
        &self,
        session: &GoogleLiveSession<'_>,
    ) -> Result<EventCursor, OperationFailure> {
        let mut host = session.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?
            .database
            .read(|store| journal::checkpoint(store, &self.provider.account))
            .map_err(storage_failure)
    }

    pub fn affects(&self, event: &Value) -> bool {
        match event["type"].as_str() {
            Some("gap") => true,
            Some("unsentMessagesChanged") => {
                let change = &event["change"];
                change[self.collection.flag()] == true
                    && (change["address"].is_null() || self.collection.contains(&change["address"]))
            }
            Some("conversationRemoved") => self.collection.conversation().is_none_or(|target| {
                event["conversationID"]
                    .as_str()
                    .is_some_and(|id| equivalent(id, target))
            }),
            _ => false,
        }
    }

    pub fn current(
        &self,
        host: &mut ControlHost,
        fence: &EventCursor,
    ) -> Result<bool, OperationFailure> {
        self.binding(host)?
            .database
            .read(|store| unchanged_since(store, fence, |event| self.affects(event)))
            .map_err(storage_failure)
    }

    pub async fn page<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        cursor: Option<&str>,
    ) -> Result<(Page, EventCursor), OperationFailure> {
        for _ in 0..3 {
            let fence = self.checkpoint(session.scope)?;
            let page = list(session, self.collection, cursor).await?;
            let mut host = session.scope.host().map_err(|_| overloaded())?;
            if self.current(&mut host, &fence)? {
                return Ok((page, fence));
            }
        }
        Err(overloaded())
    }
}

pub(in crate::service_wire::host::provider::google) struct Page {
    pub records: Vec<Record>,
    pub cursor: Option<String>,
}

pub(in crate::service_wire::host::provider::google) struct Record {
    pub id: String,
    pub address: Address,
    pub wire: DynamicMessage,
}

impl Record {
    pub fn decode(wire: DynamicMessage, collection: Collection<'_>) -> Option<Self> {
        if wire.get_field_by_number(7)?.as_ref() != &Wire::I32(collection.kind()) {
            return None;
        }
        let id = message_field(&wire, 1)?;
        let values = proto::fields(id).ok()?;
        let (id, address) = record_id(&Fields::new(&values))?;
        collection.contains(&address.value()).then(|| Self {
            id: id.into(),
            address,
            wire,
        })
    }
}

async fn list<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    collection: Collection<'_>,
    cursor: Option<&str>,
) -> Result<Page, OperationFailure> {
    let mut reply = session
        .call(
            "list_unsent_messages",
            "ListUnsentMessagesResponse",
            list_request(collection, cursor)?,
            false,
        )
        .await?;
    let decoding = || collection.decoding();
    if !reply.has_field_by_number(2) {
        return Err(decoding());
    }
    let next = match reply.take_field_by_number(3) {
        Some(Wire::String(value)) if !value.is_empty() => Some(value),
        _ => None,
    };
    if next.as_deref().is_some_and(|next| {
        !identifier(next) || cursor.is_some_and(|cursor| equivalent(cursor, next))
    }) {
        return Err(decoding());
    }
    let rows = match reply.take_field_by_number(1) {
        Some(Wire::List(rows)) if rows.len() <= PAGE_SIZE => rows,
        None => Vec::new(),
        _ => return Err(decoding()),
    };
    let mut seen = BTreeSet::new();
    let records = rows
        .into_iter()
        .map(|row| {
            let Wire::Message(row) = row else {
                return Err(decoding());
            };
            let record = Record::decode(row, collection).ok_or_else(decoding)?;
            if !seen.insert((
                identity(&record.address.conversation),
                record.address.thread.as_deref().map(identity),
                identity(&record.id),
            )) {
                return Err(decoding());
            }
            Ok(record)
        })
        .collect::<Result<_, _>>()?;
    Ok(Page {
        records,
        cursor: next,
    })
}

fn list_request(
    collection: Collection<'_>,
    cursor: Option<&str>,
) -> Result<DynamicMessage, OperationFailure> {
    let options = proto::build(
        "ListUnsentMessagesRequest.Options",
        [(5, Wire::I32(PAGE_SIZE as i32))]
            .into_iter()
            .chain(cursor.map(|value| (6, Wire::String(value.into())))),
    );
    let mode = i32::from(matches!(collection, Collection::Scheduled(_)));
    let mut scope = vec![(3, Wire::I32(collection.kind())), (5, Wire::I32(mode))];
    let decoding = || collection.decoding();
    if let Some(group) = collection.conversation() {
        scope.push((1, Wire::Message(group_id(group).ok_or_else(decoding)?)));
    }
    if let Collection::Drafts(Some(address)) = collection {
        if let Some(thread) = &address.thread {
            scope.push((
                2,
                Wire::Message(topic_id(&address.conversation, thread).ok_or_else(decoding)?),
            ));
        } else {
            scope.push((6, Wire::Bool(true)));
        }
    }
    Ok(proto::build(
        "ListUnsentMessagesRequest",
        [
            (1, Wire::Message(build_header())),
            (2, Wire::Message(options)),
            (
                3,
                Wire::Message(proto::build("ListUnsentMessagesRequest.Scope", scope)),
            ),
        ],
    ))
}

pub(in crate::service_wire::host::provider::google) fn wire_id(
    address: &Address,
    record: &str,
) -> Option<DynamicMessage> {
    Some(proto::build(
        "UnsentMessageId",
        [
            (1, Wire::String(record.into())),
            (2, Wire::Message(group_id(&address.conversation)?)),
        ]
        .into_iter()
        .chain(
            address
                .thread
                .as_ref()
                .map(|thread| (3, Wire::String(thread.clone()))),
        ),
    ))
}

pub(in crate::service_wire::host::provider::google) fn message_field(
    message: &DynamicMessage,
    number: u32,
) -> Option<DynamicMessage> {
    let Wire::Message(value) = message
        .get_field_by_number(number)
        .filter(|_| message.has_field_by_number(number))?
        .into_owned()
    else {
        return None;
    };
    Some(value)
}

pub(in crate::service_wire::host::provider::google) fn timestamp(
    timestamp: &Fields<'_, '_>,
    require_seconds: bool,
) -> Option<DateTime<Utc>> {
    let seconds = timestamp.integer_in(1, -62_135_596_800..=253_402_300_799);
    if (require_seconds || timestamp.values(1).next().is_some()) && seconds.is_none() {
        return None;
    }
    let nanos = timestamp.integer_in(2, 0..=999_999_999);
    if timestamp.values(2).next().is_some() && nanos.is_none() {
        return None;
    }
    DateTime::from_timestamp(
        seconds.unwrap_or_default(),
        nanos.unwrap_or_default() as u32,
    )
}

pub(in crate::service_wire::host::provider::google) fn timestamp_value(
    timestamp: &Fields<'_, '_>,
    require_seconds: bool,
) -> Option<String> {
    encode_deadline(self::timestamp(timestamp, require_seconds)?).ok()
}

pub(in crate::service_wire::host::provider::google) struct Composed {
    pub body: Value,
    pub known_annotations: usize,
    pub known_formats: bool,
    pub has_quote: bool,
}

pub(in crate::service_wire::host::provider::google) fn composed(
    row: &Fields<'_, '_>,
    address: &Address,
) -> Option<Composed> {
    let text = row.text(4).unwrap_or_default();
    let mut annotations = annotation_content(&row.repeated(5), text, false, false).ok()?;
    let known_annotations =
        annotations.mentions.len() + annotations.formatting.len() + annotations.custom_emoji.len();
    let known_formats = annotations.formatting.iter().all(|format| {
        format["style"]
            .as_str()
            .is_some_and(|style| !style.starts_with("providerFormat."))
    });
    for emoji in &mut annotations.custom_emoji {
        emoji["emoji"].as_object_mut()?.remove("imageToken");
    }
    let quote = row.nested(6).and_then(|reference| {
        let id = reference.nested(1)?;
        let (_, from, thread) = message_address(&id)?;
        if !matches!(reference.integer(15).unwrap_or_default(), 0 | 1)
            || !equivalent(&from, &address.conversation)
            || thread.is_empty()
        {
            return None;
        }
        message_reference::decode(&reference, &address.conversation)
            .ok()
            .flatten()
            .filter(|(kind, _)| *kind == "quote")
            .map(|(_, quote)| quote)
    });
    let has_quote = quote.is_some();
    let mut content = Map::new();
    let mut body = json!({"text":text});
    if !annotations.mentions.is_empty() {
        body["mentions"] = json!(annotations.mentions);
    }
    if !annotations.formatting.is_empty() {
        content.insert("formatting".into(), json!(annotations.formatting));
    }
    if !annotations.custom_emoji.is_empty() {
        content.insert("customEmoji".into(), json!(annotations.custom_emoji));
    }
    if let Some(quote) = quote {
        content.insert("quote".into(), quote);
    }
    if !content.is_empty() {
        body["content"] = Value::Object(content);
    }
    Some(Composed {
        body,
        known_annotations,
        known_formats,
        has_quote,
    })
}

pub(in crate::service_wire::host::provider::google) fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

pub(in crate::service_wire::host::provider::google) async fn write<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    header: DynamicMessage,
    record: DynamicMessage,
    mask: Option<DynamicMessage>,
    collection: Collection<'_>,
) -> Result<Option<Record>, OperationFailure> {
    let id = message_field(&record, 1).ok_or_else(|| collection.decoding())?;
    let fields = [(1, Wire::Message(header)), (2, Wire::Message(record))];
    let (method, request) = if let Some(mask) = mask {
        (
            "update_unsent_message",
            proto::build(
                "UpdateUnsentMessageRequest",
                fields.into_iter().chain([(3, Wire::Message(mask))]),
            ),
        )
    } else {
        (
            "create_unsent_message",
            proto::build("CreateUnsentMessageRequest", fields),
        )
    };
    let Ok(response) = session
        .call(method, "WriteUnsentMessageResponse", request, true)
        .await
    else {
        return Ok(None);
    };
    let Some(record) = message_field(&response, 1) else {
        return Ok(None);
    };
    if message_field(&record, 1).is_some_and(|address| address != id) {
        return Err(collection.decoding());
    }
    let confirmed =
        message_field(&response, 2).is_some_and(|revision| revision.has_field_by_number(1));
    Ok(confirmed
        .then(|| Record::decode(record, collection))
        .flatten())
}

pub(in crate::service_wire::host::provider::google) fn update_mask(
    fields: &[i32],
    nested: Option<DynamicMessage>,
) -> DynamicMessage {
    proto::build(
        "UnsentMessageUpdateMask",
        [
            (
                2,
                Wire::List(fields.iter().copied().map(Wire::I32).collect()),
            ),
            (3, Wire::Bool(false)),
        ]
        .into_iter()
        .chain(nested.map(|field| (1, Wire::List(vec![Wire::Message(field)])))),
    )
}

pub(in crate::service_wire::host::provider::google) async fn delete<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    id: DynamicMessage,
) -> Result<bool, OperationFailure> {
    let response = session
        .call(
            "delete_unsent_message",
            "DeleteUnsentMessageResponse",
            proto::build(
                "DeleteUnsentMessageRequest",
                [(1, Wire::Message(build_header())), (2, Wire::Message(id))],
            ),
            true,
        )
        .await?;
    Ok(message_field(&response, 1).is_some_and(|value| value.has_field_by_number(1)))
}
