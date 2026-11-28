use super::{
    super::{
        GoogleLiveSession,
        activity::{thread_fact, topic_address},
        message_address, message_event, proto,
        recovery::build_header,
    },
    wire::{ListingError, Page, ReadStateCoverage, append_thread_facts},
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    service_wire::{
        OperationFailure,
        host::records::{equivalent, identity},
    },
    storage::{Error, Storage},
};
use prost_reflect::{Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    vec,
    vec::Vec,
};
use tokio::sync::watch;

const PAGE_SIZE: i32 = 30;

pub(super) async fn load(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
) -> Result<Page, OperationFailure> {
    let failure = |error: ListingError| error.failure("Could not load followed threads.");
    let response = api
        .call(
            RpcRequest {
                method: "paginated_world",
                body: request(),
                xsrf_token: scope.xsrf_token,
                maximum_response_bytes: 4 * 1024 * 1024,
            },
            cookies,
            shutdown,
        )
        .await
        .map_err(|_| failure(ListingError::Transport))?;
    if response.status != 200 {
        return Err(failure(ListingError::Transport));
    }
    if response.body.is_empty() {
        return Ok(Page {
            messages: Vec::new(),
            complete: false,
            events: Vec::new(),
        });
    }
    let fields = response
        .candidates()
        .find_map(|(_, candidate)| {
            proto::fields(proto::decode("PaginatedWorldResponse", candidate.as_ref()).ok()?).ok()
        })
        .ok_or_else(|| failure(ListingError::Decoding))?;
    parse(Fields::new(&fields)).map_err(failure)
}

fn parse(response: Fields<'_, '_>) -> Result<Page, ListingError> {
    let mut rows = Vec::new();
    let mut events = Vec::new();
    let mut topics = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for entity in response.repeated(7) {
        let Some(topic) = entity.nested(1) else {
            continue;
        };
        let Some((conversation, thread)) = topic.nested(1).and_then(|id| topic_address(&id)) else {
            continue;
        };
        let key = (identity(&conversation), identity(thread));
        if !topics.insert(key) || topics.len() > PAGE_SIZE as usize {
            return Err(ListingError::Decoding);
        }
        events.push(thread_fact(
            &conversation,
            thread,
            json!({"type":"followed","followed":true}),
        ));
        let mut has_reply = false;
        for wire in topic.repeated(7) {
            let Some((id, parent, row_thread)) = wire.nested(1).and_then(|id| message_address(&id))
            else {
                continue;
            };
            if !equivalent(&parent, &conversation)
                || !equivalent(row_thread, thread)
                || !ids.insert(identity(id))
            {
                return Err(ListingError::Decoding);
            }
            has_reply |= wire.boolean(34).unwrap_or(!equivalent(id, thread));
            let created = wire.integer(3).unwrap_or_default();
            if let Ok(Some(mut event)) = message_event(wire, false) {
                rows.push((created, event["message"].take()));
            }
        }
        if has_reply {
            append_thread_facts(
                &mut events,
                &conversation,
                thread,
                topic.nested(11),
                ReadStateCoverage::Followed,
            );
        }
    }
    rows.sort_by_key(|(created, _)| *created);
    Ok(Page {
        messages: rows.into_iter().map(|(_, message)| message).collect(),
        complete: false,
        events,
    })
}

pub(super) fn retain_visible(storage: &Storage<'_>, page: &mut Page) -> Result<(), Error> {
    let mut visibility = BTreeMap::new();
    for fact in &page.events {
        let id = fact["conversationID"].as_str().ok_or(Error::Codec)?;
        if let Entry::Vacant(entry) = visibility.entry(identity(id)) {
            entry.insert(storage.may_restore_conversation(id.as_bytes(), None)?);
        }
    }
    let visible = |value: &Value| {
        value["conversationID"]
            .as_str()
            .is_some_and(|id| visibility.get(&identity(id)) == Some(&true))
    };
    page.messages.retain(visible);
    page.events.retain(visible);
    Ok(())
}

fn request() -> Vec<u8> {
    let label = proto::build("TopicLabelId", [(1, Wire::I32(1))]);
    let topic_filter = proto::build(
        "WorldTopicFilter",
        [
            (2, Wire::List(vec![Wire::Message(label)])),
            (4, Wire::Bool(true)),
        ],
    );
    let topic_option = proto::build(
        "WorldTopicOption",
        [
            (
                1,
                Wire::Message(proto::build(
                    "ListMessagesOption",
                    [(1, Wire::I32(1)), (2, Wire::Bool(true))],
                )),
            ),
            (2, boolean_message("GetGroupOption", 1)),
        ],
    );
    let section = proto::build(
        "WorldSectionRequest",
        [
            (1, Wire::I32(PAGE_SIZE)),
            (4, boolean_message("WorldFilter", 17)),
            (9, Wire::Message(topic_filter)),
            (10, Wire::Message(topic_option)),
            (
                11,
                Wire::Message(proto::build("Sort", [(1, Wire::EnumNumber(1))])),
            ),
            (
                15,
                Wire::Message(proto::build("Section", [(1, Wire::EnumNumber(1))])),
            ),
        ],
    );
    proto::build(
        "PaginatedWorldRequest",
        [
            (1, Wire::Message(build_header())),
            (2, Wire::List(vec![Wire::Message(section)])),
            (
                4,
                Wire::List(
                    [4, 2, 5, 6, 7, 3]
                        .into_iter()
                        .map(Wire::EnumNumber)
                        .collect(),
                ),
            ),
            (5, Wire::Bool(true)),
        ],
    )
    .encode_to_vec()
}

fn boolean_message(name: &str, field: u32) -> Wire {
    Wire::Message(proto::build(name, [(field, Wire::Bool(true))]))
}
