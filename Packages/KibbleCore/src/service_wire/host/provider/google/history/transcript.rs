use super::{
    super::{
        GoogleLiveSession, activity, conversation_id, message_address, message_event, proto,
        recovery::build_header,
        search::query_message,
        writes::{group_id, topic_id},
    },
    invalid_request,
    wire::{
        ListingError, Page, ReadStateCoverage, append_thread_facts, list_messages_request, listing,
    },
};
use crate::{
    channel_http::{CookieStore, GoogleRpc},
    pblite::Fields,
    service_wire::{
        OperationFailure,
        host::{
            records::{equivalent, identity},
            runtime::now,
        },
    },
    storage::{ColumnValue, Error, ProjectionQuery, Storage},
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    format, vec,
    vec::Vec,
};
use tokio::sync::watch;

const PAGE_SIZE: i32 = 50;

pub(super) struct Inputs<'a> {
    before: Option<&'a str>,
    anchor: Option<i64>,
    head: i64,
}

pub(super) fn inputs<'a>(
    storage: &Storage<'_>,
    conversation: &str,
    before: Option<&'a str>,
    search_hits: Option<&super::super::search::Anchors>,
) -> Result<Inputs<'a>, Error> {
    let mut inputs = Inputs {
        before,
        anchor: None,
        head: 0,
    };
    if let Some(before) = before {
        storage.read_projection(ProjectionQuery::Message(before.as_bytes()), |mut row| {
            row.visit(|column, value| {
                match (column, value) {
                    (b"conversationID", ColumnValue::Text(parent)) => {
                        let parent = core::str::from_utf8(parent).map_err(|_| Error::Codec)?;
                        if !equivalent(parent, conversation) {
                            return Err(Error::Invalid);
                        }
                    }
                    (b"createdAt", value) => inputs.anchor = timestamp_micros(value),
                    _ => {}
                }
                Ok(())
            })
        })?;
        if inputs.anchor.is_none() {
            if let Some(search_hits) = search_hits {
                inputs.anchor = search_hits.before(conversation, before, storage)?;
            }
        }
    } else {
        storage.read_projection(
            ProjectionQuery::Conversation(conversation.as_bytes()),
            |mut row| {
                row.visit(|column, value| {
                    if column == b"latestMainMessageAt" {
                        inputs.head = timestamp_micros(value).unwrap_or_default();
                    }
                    Ok(())
                })
            },
        )?;
    }
    Ok(inputs)
}

fn timestamp_micros(value: ColumnValue<'_>) -> Option<i64> {
    let seconds = match value {
        ColumnValue::Integer(seconds) => seconds as f64,
        ColumnValue::Real(seconds) => seconds,
        _ => return None,
    };
    let micros = (seconds * 1_000_000.0).round();
    (micros.is_finite() && (0.0..i64::MAX as f64).contains(&micros) && micros > 0.0)
        .then_some(micros as i64)
}

pub(super) async fn load(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    conversation: &str,
    inputs: Inputs<'_>,
) -> Result<Page, OperationFailure> {
    let group = group_id(conversation).ok_or_else(invalid_request)?;
    let anchor = match (inputs.before, inputs.anchor) {
        (Some(id), None) => {
            Some(resolve_root(scope, api, cookies, shutdown.clone(), conversation, id).await?)
        }
        (_, anchor) => anchor,
    };
    let mut page = load_topics(
        scope,
        api,
        cookies,
        shutdown.clone(),
        conversation,
        &group,
        TopicsRead::History(anchor),
    )
    .await
    .map_err(|error| error.failure("Could not load conversation history."))?;
    if let Some(anchor) = anchor {
        page.rows.retain(|row| row.created < anchor);
    } else if let Some(anchor) = page.latest_anchor(inputs.head, now().timestamp_micros()) {
        match load_topics(
            scope,
            api,
            cookies,
            shutdown,
            conversation,
            &group,
            TopicsRead::History(Some(anchor)),
        )
        .await
        {
            Ok(newest) => page.merge(newest),
            Err(error) => page.events.push(json!({
                "type":"backendError",
                "error":error.failure("Could not load the newest conversation history.").details
            })),
        }
    }
    Ok(Page {
        messages: page.rows.into_iter().map(|row| row.message).collect(),
        complete: false,
        events: page.events,
    })
}

async fn resolve_root(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    conversation: &str,
    id: &str,
) -> Result<i64, OperationFailure> {
    let topic = topic_id(conversation, id).ok_or_else(invalid_request)?;
    let response = listing(
        scope,
        api,
        cookies,
        shutdown,
        "list_messages",
        "ListMessagesResponse",
        list_messages_request(&topic, 1),
    )
    .await
    .map_err(|error| error.failure("Could not resolve the history cursor."))?;
    root_timestamp(Fields::new(&response), conversation, id).ok_or_else(|| {
        ListingError::Decoding
            .failure("The history cursor could not be resolved to its original message.")
    })
}

fn root_timestamp(response: Fields<'_, '_>, conversation: &str, id: &str) -> Option<i64> {
    let rows = response.repeated(1);
    let [root] = rows.as_slice() else {
        return None;
    };
    let (message, parent, topic) = message_address(&root.nested(1)?)?;
    if !equivalent(message, id)
        || !equivalent(&parent, conversation)
        || !equivalent(topic, id)
        || root.boolean(34) == Some(true)
    {
        return None;
    }
    root.integer(3).filter(|&time| time > 0)
}

pub(in crate::service_wire::host::provider::google) async fn preview(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    conversation: &str,
    group: &DynamicMessage,
) -> Result<Vec<Value>, OperationFailure> {
    let page = load_topics(
        scope,
        api,
        cookies,
        shutdown,
        conversation,
        group,
        TopicsRead::Preview,
    )
    .await
    .map_err(|error| error.failure("Could not load conversation preview."))?;
    let mut roots: Vec<_> = page
        .rows
        .into_iter()
        .rev()
        .filter(|row| row.message["isReply"] != true && row.message["isDeleted"] != true)
        .take(PAGE_SIZE as usize)
        .map(|row| row.message)
        .collect();
    roots.reverse();
    Ok(roots)
}

enum TopicsRead {
    History(Option<i64>),
    Preview,
}

async fn load_topics(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    conversation: &str,
    group: &DynamicMessage,
    read: TopicsRead,
) -> Result<TopicsPage, ListingError> {
    let anchor = match read {
        TopicsRead::History(anchor) => anchor,
        TopicsRead::Preview => None,
    };
    let fetched = listing(
        scope,
        api,
        cookies,
        shutdown,
        "list_topics",
        "ListTopicsResponse",
        topics_request(group, anchor),
    )
    .await?;
    parse_topics(Fields::new(&fetched), conversation, read)
}

fn topics_request(group: &DynamicMessage, anchor: Option<i64>) -> Vec<u8> {
    let mut fields = vec![
        (2, Wire::I32(PAGE_SIZE)),
        (3, Wire::I32(PAGE_SIZE)),
        (8, Wire::Message(group.clone())),
        (100, Wire::Message(build_header())),
    ];
    if let Some(anchor) = anchor {
        let time = proto::build(
            "ListTopicsRequest.TopicsFilter.TimeAnchor",
            [(1, Wire::I64(anchor))],
        );
        let filter = proto::build("ListTopicsRequest.TopicsFilter", [(5, Wire::Message(time))]);
        fields.push((4, Wire::Message(filter)));
        fields.push((11, Wire::I32(2)));
    }
    proto::build("ListTopicsRequest", fields).encode_to_vec()
}

struct Row {
    created: i64,
    message: Value,
}

struct TopicsPage {
    rows: Vec<Row>,
    events: Vec<Value>,
    topics: usize,
    reached_latest: Option<bool>,
}

impl TopicsPage {
    fn latest_anchor(&self, head: i64, now: i64) -> Option<i64> {
        if self.topics >= PAGE_SIZE as usize || self.reached_latest == Some(false) {
            Some(head.max(now))
        } else {
            let newest_root = self
                .rows
                .iter()
                .filter(|row| row.message["isReply"] != true)
                .map(|row| row.created)
                .max()
                .unwrap_or_default();
            (head > newest_root).then_some(head)
        }
    }

    fn merge(&mut self, newest: Self) {
        let mut rows = BTreeMap::new();
        for row in self.rows.drain(..).chain(newest.rows) {
            let id = row.message["id"].as_str().expect("validated message ID");
            rows.insert(identity(id), row);
        }
        self.rows = rows.into_values().collect();
        self.rows.sort_by(|a, b| {
            a.created
                .cmp(&b.created)
                .then_with(|| a.message["id"].as_str().cmp(&b.message["id"].as_str()))
        });
        self.events.extend(newest.events);
    }
}

fn parse_topics(
    response: Fields<'_, '_>,
    conversation: &str,
    read: TopicsRead,
) -> Result<TopicsPage, ListingError> {
    let topics = response.repeated(1);
    if topics.len() > PAGE_SIZE as usize {
        return Err(ListingError::Decoding);
    }
    let mut page = TopicsPage {
        rows: Vec::new(),
        events: Vec::new(),
        topics: topics.len(),
        reached_latest: response.boolean(5),
    };
    if let Some(set) = response.nested(6) {
        page.events.push(activity::receipt_fact(conversation, set));
    }
    let mut ids = BTreeSet::new();
    let mut skipped = 0;
    for topic in topics {
        let address = topic.nested(1);
        if let Some(group) = address.as_ref().and_then(|id| id.nested(3)) {
            if !conversation_id(&group).is_some_and(|parent| equivalent(&parent, conversation)) {
                return Err(ListingError::Decoding);
            }
        }
        let thread = address
            .as_ref()
            .and_then(|id| id.text(2))
            .filter(|id| !id.is_empty());
        let replies = topic.repeated(7);
        let count = replies.len();
        let start = page.rows.len();
        for reply in replies {
            let Some((id, parent, row_thread)) = reply
                .nested(1)
                .and_then(|address| message_address(&address))
            else {
                skipped += 1;
                continue;
            };
            if !equivalent(&parent, conversation)
                || thread.is_some_and(|id| !equivalent(id, row_thread))
                || !ids.insert(identity(id))
            {
                return Err(ListingError::Decoding);
            }
            let created = reply.integer(3).unwrap_or_default();
            let message = match read {
                TopicsRead::History(_) => message_event(reply, false)
                    .map(|event| event.map(|mut event| event["message"].take())),
                TopicsRead::Preview => query_message(reply),
            };
            match message {
                Ok(Some(message)) => page.rows.push(Row { created, message }),
                _ => skipped += 1,
            }
        }
        let mapped = &page.rows[start..];
        if let Some(thread) =
            thread.filter(|_| mapped.iter().any(|row| row.message["isReply"] == true))
        {
            let complete = matches!(read, TopicsRead::History(None))
                && count < PAGE_SIZE as usize
                && count == mapped.len();
            append_thread_facts(
                &mut page.events,
                conversation,
                thread,
                topic.nested(11),
                ReadStateCoverage::History {
                    count: complete.then_some(count),
                },
            );
        }
    }
    if skipped > 0 {
        page.events.push(json!({"type":"backendError","error":{
            "type":"unknown","message":format!("{skipped} message(s) could not be mapped and were skipped")
        }}));
    }
    page.rows.sort_by_key(|row| row.created);
    Ok(page)
}
