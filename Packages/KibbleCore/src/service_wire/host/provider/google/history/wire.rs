use super::super::{
    GoogleLiveSession, activity::thread_fact, message_address, message_event,
    message_read::THREAD_PAGE_SIZE, micros, proto, recovery::build_header,
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::{Fields, Value as ProtoFields},
    service_wire::{
        OperationFailure,
        host::records::{equivalent, identity},
    },
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{collections::BTreeSet, vec::Vec};
use tokio::sync::watch;

const MAXIMUM_PAGE_BYTES: usize = 16 * 1024 * 1024;

pub(super) async fn list_messages(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    topic: &DynamicMessage,
    conversation: &str,
    thread: &str,
) -> Result<Page, OperationFailure> {
    let response = listing(
        scope,
        api,
        cookies,
        shutdown,
        "list_messages",
        "ListMessagesResponse",
        list_messages_request(topic, THREAD_PAGE_SIZE),
    )
    .await
    .map_err(|error| error.failure("Could not load the thread."))?;
    decode_page(Fields::new(&response), conversation, thread)
}

pub(super) async fn listing(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    method: &'static str,
    response_schema: &str,
    body: Vec<u8>,
) -> Result<ProtoFields<'static>, ListingError> {
    let response = api
        .call(
            RpcRequest {
                method,
                body,
                xsrf_token: scope.xsrf_token,
                maximum_response_bytes: MAXIMUM_PAGE_BYTES,
            },
            cookies,
            shutdown,
        )
        .await
        .map_err(|_| ListingError::Transport)?;
    if response.status != 200 {
        return Err(ListingError::Transport);
    }
    if response.body.is_empty() {
        return Ok(ProtoFields::Array(Vec::new()));
    }
    response
        .candidates()
        .find_map(|(_, bytes)| {
            let decoded = proto::decode(response_schema, &bytes).ok()?;
            decoded.fields().next()?;
            proto::fields(decoded).ok()
        })
        .ok_or(ListingError::Decoding)
}

pub(super) struct Page {
    pub messages: Vec<Value>,
    pub complete: bool,
    pub events: Vec<Value>,
}

pub(super) enum ReadStateCoverage {
    History { count: Option<usize> },
    Followed,
}

pub(super) fn append_thread_facts(
    events: &mut Vec<Value>,
    conversation: &str,
    thread: &str,
    state: Option<Fields<'_, '_>>,
    coverage: ReadStateCoverage,
) {
    let mut append = |change| events.push(thread_fact(conversation, thread, change));
    if let ReadStateCoverage::History { count: Some(count) } = coverage {
        append(json!({"type":"counted","messages":count}));
    }
    let snapshot = matches!(coverage, ReadStateCoverage::History { .. });
    if let Some(read) = state
        .as_ref()
        .and_then(|state| state.integer(2))
        .filter(|time| *time > 0 || (snapshot && *time == 0))
        .and_then(micros)
    {
        append(json!({"type":"read","upTo":read}));
    }
    let mark = state
        .as_ref()
        .and_then(|state| state.integer(14))
        .filter(|time| *time > 0)
        .and_then(micros);
    if snapshot || mark.is_some() {
        append(json!({"type":"markedUnread","at":mark}));
    }
}

fn decode_page(
    body: Fields<'_, '_>,
    conversation: &str,
    thread: &str,
) -> Result<Page, OperationFailure> {
    let mut messages = Vec::new();
    let mut ids = BTreeSet::new();
    let mut count = 0;
    for row in body.repeated(1) {
        count += 1;
        let Some((id, parent, topic)) = row.nested(1).and_then(|address| message_address(&address))
        else {
            continue;
        };
        if !equivalent(&parent, conversation)
            || !equivalent(topic, thread)
            || !ids.insert(identity(id))
        {
            return Err(ListingError::Decoding.failure("The thread history could not be read."));
        }
        let created = row.integer(3).unwrap_or_default();
        if let Ok(Some(mut event)) = message_event(row, false) {
            messages.push((created, id, event["message"].take()));
        }
    }
    messages.sort_by_key(|(created, id, _)| (*created, *id));
    let complete = count < THREAD_PAGE_SIZE as usize
        && count == messages.len()
        && body.boolean(3) != Some(false)
        && body.boolean(4) != Some(false)
        && (count > 0 || (body.boolean(3) == Some(true) && body.boolean(4) == Some(true)));
    Ok(Page {
        messages: messages
            .into_iter()
            .map(|(_, _, message)| message)
            .collect(),
        complete,
        events: Vec::new(),
    })
}

pub(super) fn list_messages_request(topic: &DynamicMessage, size: i32) -> Vec<u8> {
    let parent = proto::build("MessageParentId", [(4, Wire::Message(topic.clone()))]);
    proto::build(
        "ListMessagesRequest",
        [
            (1, Wire::Message(parent)),
            (2, Wire::I32(size)),
            (100, Wire::Message(build_header())),
        ],
    )
    .encode_to_vec()
}

pub(super) async fn read_followed(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    topic: &DynamicMessage,
) -> Option<bool> {
    let body = proto::build(
        "GetUserTopicMetadataRequest",
        [(1, Wire::Message(topic.clone()))],
    )
    .encode_to_vec();
    let response = api
        .call(
            RpcRequest {
                method: "get_user_topic_metadata",
                body,
                xsrf_token: scope.xsrf_token,
                maximum_response_bytes: 64 * 1024,
            },
            cookies,
            shutdown,
        )
        .await
        .ok()?;
    if response.status != 200 {
        return None;
    }
    response.candidates().find_map(|(_, bytes)| {
        let decoded = proto::decode("GetUserTopicMetadataResponse", &bytes).ok()?;
        let Wire::Bool(muted) = decoded.get_field_by_number(2)?.into_owned() else {
            return None;
        };
        decoded.has_field_by_number(2).then_some(!muted)
    })
}

pub(super) enum ListingError {
    Transport,
    Decoding,
}

impl ListingError {
    pub(super) fn failure(self, message: &str) -> OperationFailure {
        let kind = match self {
            Self::Transport => "transport",
            Self::Decoding => "decoding",
        };
        OperationFailure {
            code: "providerFailure".into(),
            details: Some(json!({"type":kind,"message":message})),
        }
    }
}
