mod links;

use super::{
    GoogleLiveSession, ProviderIngressError, history::identifier, mapped_message,
    message_read::group,
};
use crate::{
    channel_host::Ticket,
    channel_http::{BatchRequest, CookieStore, GoogleRpc, batch_answer},
    pblite::{Fields, Value as Pblite},
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session, encode_reply,
            provider::{
                commands::until_deadline, fields::Fields as MessageFields, media, message, seconds,
            },
            provider_failure,
            records::equivalent,
            refusal,
            runtime::now,
        },
        parse_deadline,
    },
    storage::MessageIdentity,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    format,
    string::{String, ToString},
    sync::Arc,
    time::{Duration, Instant},
    vec::Vec,
};
use tokio::sync::watch;

const RPC: &str = "SBNmJb";
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_CURSOR_BYTES: usize = 64 * 1024;
const MAX_TOKEN_BYTES: usize = 8 * 1024;
const MAX_ANCHORS: usize = 4096;
const ANCHOR_LIFETIME: Duration = Duration::from_secs(900);

#[derive(Default)]
pub(in crate::service_wire::host) struct Anchors(VecDeque<Anchor>);

struct Anchor {
    conversation: String,
    id: String,
    micros: i64,
    expires: Instant,
}

impl Anchors {
    fn remember(&mut self, hits: &[Value]) {
        let expires = Instant::now() + ANCHOR_LIFETIME;
        for hit in hits.iter().rev().take(MAX_ANCHORS) {
            let (Some(conversation), Some(id), Ok(Some(micros))) = (
                hit["conversationID"].as_str(),
                hit["id"].as_str(),
                date(hit["createdAt"].as_str()),
            ) else {
                continue;
            };
            if conversation.len() > 1024 || id.len() > 1024 {
                continue;
            }
            self.0.push_back(Anchor {
                conversation: conversation.into(),
                id: id.into(),
                micros,
                expires,
            });
        }
        let evicted = self.0.len().saturating_sub(MAX_ANCHORS);
        self.0.drain(..evicted);
    }

    pub(in crate::service_wire::host) fn before(
        &self,
        conversation: &str,
        id: &str,
        storage: &crate::storage::Storage<'_>,
    ) -> Result<Option<i64>, crate::storage::Error> {
        let now = Instant::now();
        let Some(hit) = self.0.iter().rev().find(|hit| {
            hit.expires > now
                && equivalent(&hit.conversation, conversation)
                && equivalent(&hit.id, id)
        }) else {
            return Ok(None);
        };
        let address = MessageIdentity {
            id: id.as_bytes(),
            conversation: conversation.as_bytes(),
            local_id: None,
            created_at: hit.micros as f64 / 1_000_000.0,
        };
        if storage.cleared_history(&address)?
            || storage
                .current_message_version(address.id)?
                .is_some_and(|version| version.deleted)
        {
            return Ok(None);
        }
        Ok(Some(hit.micros))
    }
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Query {
    text: Option<String>,
    from: Option<String>,
    conversation: Option<String>,
    older_than: Option<String>,
    newer_than: Option<String>,
    has_file: Option<bool>,
    has_link: Option<bool>,
    mentions_me: Option<bool>,
    order: Option<String>,
}

impl Query {
    fn normalize(&mut self) {
        self.text.get_or_insert_with(String::new);
        self.has_file.get_or_insert(false);
        self.has_link.get_or_insert(false);
        self.mentions_me.get_or_insert(false);
        self.order.get_or_insert_with(|| "relevance".into());
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cursor {
    runtime: String,
    query: Query,
    #[serde(rename = "queryID")]
    query_id: String,
    page_token: String,
}

pub struct SearchRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    self_id: String,
    runtime: String,
    query: Query,
    query_id: String,
    previous: Option<String>,
    older: Option<i64>,
    newer: Option<i64>,
    _permit: Arc<()>,
}

impl SearchRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let (account, provider) = host.provider_target(request, context, now)?;
        let query_value = &request.payload["query"];
        if !query_value.is_object() || query_value.to_string().len() > MAX_QUERY_BYTES {
            return Err(invalid());
        }
        let mut query: Query =
            serde_json::from_value(query_value.clone()).map_err(|_| invalid())?;
        query.normalize();
        if let Some(from) = &query.from {
            identifier(&json!(from))?;
        }
        if let Some(conversation) = &query.conversation {
            identifier(&json!(conversation))?;
            group(conversation).ok_or_else(invalid)?;
        }
        let older = date(query.older_than.as_deref())?;
        let newer = date(query.newer_than.as_deref())?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let status = binding.runtime.as_ref().ok_or_else(overloaded)?;
        if !status.supports_batch() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let channel = status
            .channel_changes()
            .borrow()
            .as_ref()
            .ok_or_else(overloaded)?
            .channel;
        let runtime = status.generation_id().to_string();
        let (query_id, previous) = match &request.payload["cursor"] {
            Value::Null => (uuid::Uuid::new_v4().to_string(), None),
            value => {
                let token = value
                    .as_str()
                    .filter(|value| value.len() <= MAX_CURSOR_BYTES)
                    .ok_or_else(invalid)?;
                let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| invalid())?;
                let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if cursor.runtime != runtime
                    || cursor.query != query
                    || uuid::Uuid::parse_str(&cursor.query_id).is_err()
                    || !valid_token(&cursor.page_token)
                {
                    return Err(invalid());
                }
                (cursor.query_id, Some(cursor.page_token))
            }
        };
        let permit = host.provider_work(&provider.account)?;
        Ok(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            self_id: account.self_id,
            runtime,
            query,
            query_id,
            previous,
            older,
            newer,
            _permit: permit,
        })
    }

    pub(in crate::service_wire::host) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, owner: &ProviderHandle) -> bool {
        self.provider.account == owner.account && self.provider.ticket == owner.ticket
    }

    pub(in crate::service_wire::host) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(overloaded()))
    }

    pub(in crate::service_wire::host) async fn run(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Vec<u8>, EndpointError> {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            Ok(self
                .binding(&mut host)?
                .runtime
                .as_ref()
                .ok_or_else(overloaded)?
                .channel_changes())
        })();
        let request_shutdown = shutdown.clone();
        let result = match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => Err(overloaded()),
                _ = connection.wait_for(|link| link.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
                response = self.read(scope, api, cookies, request_shutdown) => response,
            },
        };
        encode_reply(self.header, result)
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        if self.deadline.is_some_and(|deadline| deadline <= now()) {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let current = binding
            .runtime
            .as_ref()
            .and_then(|status| status.channel_changes().borrow().map(|link| link.channel));
        if current != Some(self.channel) {
            return Err(overloaded());
        }
        Ok(binding)
    }

    fn payload(&self, millis: i64) -> Value {
        let (said_in, scope) = match self.query.conversation.as_deref().and_then(group) {
            Some((1, _, id)) => (
                json!([null, [format!("space/{id}"), id, 2]]),
                json!([null, null, null, [[[[id]], 1]]]),
            ),
            _ => (json!([]), json!([[[[[[1]]]]], [[[1]]]])),
        };
        let filter = json!([
            said_in,
            self.query.from.as_deref().map(|id| json!([[id]])),
            self.older.map(|date| json!([null, date.to_string()])),
            (self.query.has_file == Some(true)).then(|| json!([[2]])),
            self.previous.is_none().then_some(&self.query_id),
            (self.query.mentions_me == Some(true)).then(|| json!([[[[&self.self_id]]]])),
            i32::from(self.query.has_link == Some(true)),
            scope,
        ]);
        let order = if self.query.order.as_deref() == Some("newest") {
            2
        } else {
            3
        };
        json!([
            null,
            self.previous,
            null,
            self.query.text,
            null,
            self.query_id,
            filter,
            self.previous.as_ref().map(|_| millis),
            [order],
            null,
            0,
            null,
            1,
        ])
    }

    async fn read(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Value, OperationFailure> {
        let response = api
            .call_batch(
                BatchRequest {
                    rpc: RPC,
                    source: "/app/search",
                    payload: self.payload(now().timestamp_millis()),
                },
                cookies,
                shutdown,
            )
            .await
            .map_err(|_| provider_failure())?;
        if response.status == 401 {
            return Err(refusal(Failure::AuthenticationRequired));
        }
        if response.status != 200 {
            return Err(provider_failure());
        }
        let page = batch_answer(&response.body, RPC).ok_or_else(decoding)?;
        let token = page
            .first()
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        if token.is_some_and(|value| !valid_token(value) || Some(value) == self.previous.as_deref())
        {
            return Err(decoding());
        }
        let next = token.map(|token| self.cursor(token)).transpose()?;
        let mut hits = Vec::new();
        if let Some(rows) = page.get(9).and_then(Value::as_array) {
            for row in rows {
                if let Some((message, created)) = hit(row) {
                    let same_group =
                        self.query
                            .conversation
                            .as_deref()
                            .is_none_or(|conversation| {
                                message["conversationID"]
                                    .as_str()
                                    .is_some_and(|group| equivalent(group, conversation))
                            });
                    if same_group && self.newer.is_none_or(|date| created > date) {
                        hits.push(message);
                    }
                }
            }
        }

        let mut host = scope.host().map_err(|_| overloaded())?;
        let binding = self.binding(&mut host)?;
        let mut indexed = json!({ "messages": hits });
        binding
            .database
            .write(|storage| {
                let rows = indexed["messages"]
                    .as_array_mut()
                    .ok_or(crate::storage::Error::Codec)?;
                let mut visible = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if message::visible_in_query(storage, MessageFields::new(&row)?)? {
                        visible.push(row);
                    }
                }
                *rows = visible;
                media::index_query_messages(storage, &indexed, seconds(now()))
            })
            .map_err(|_| provider_failure())?;
        let hits = indexed["messages"].take();
        if let (Some(status), Some(rows)) = (binding.runtime.as_mut(), hits.as_array()) {
            status.search_anchors.remember(rows);
            if let Some(profiles) = &status.profiles {
                profiles.enqueue(rows.iter().filter_map(|row| {
                    row["sender"]
                        .as_str()
                        .filter(|id| (1..=1024).contains(&id.len()))
                        .map(String::from)
                }));
            }
        }
        Ok(json!({"hits":hits, "next":next}))
    }

    fn cursor(&self, token: &str) -> Result<String, OperationFailure> {
        let cursor = json!({
            "runtime": self.runtime,
            "query": self.query,
            "queryID": self.query_id,
            "pageToken": token,
        });
        let value =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).map_err(|_| provider_failure())?);
        if value.len() > MAX_CURSOR_BYTES {
            return Err(decoding());
        }
        Ok(value)
    }
}

fn hit(raw: &Value) -> Option<(Value, i64)> {
    let bytes = serde_json::to_vec(raw).ok()?;
    let wrapped = Pblite::parse(&bytes).ok()?;
    let fields = wrapped.array()?.first()?;
    fields.array()?;
    let reference = fields.positional_field(3)?.array()?;
    let conversation = reference.first()?.text()?;
    let (variant, _, group_id) = group(conversation)?;
    if reference.get(1)?.text()? != group_id
        || (variant == 1 && reference.get(2).and_then(Pblite::integer) != Some(2))
    {
        return None;
    }
    let address = fields.positional_field(18)?.array()?;
    let id = address.first()?.text().filter(|id| !id.is_empty())?;
    let topic = address
        .get(2)
        .and_then(Pblite::array)
        .and_then(|item| item.first())
        .and_then(Pblite::text)
        .unwrap_or_default();
    let sender = fields
        .positional_field(5)
        .and_then(Pblite::array)
        .and_then(|item| item.first())
        .and_then(Pblite::text)
        .unwrap_or_default();
    let text = fields
        .positional_field(6)
        .and_then(Pblite::text)
        .unwrap_or_default();
    let created = fields.positional_field(12)?.integer()?;
    let annotations = fields
        .positional_field(9)
        .and_then(Pblite::array)
        .unwrap_or_default();
    let normalized: Vec<_> = annotations
        .iter()
        .filter(|item| !highlight(item))
        .filter_map(|value| value.json().ok())
        .collect();
    let field = variant.to_string();
    let group = json!({field:[group_id]});
    let provider = json!([{
        "1": [[{"4": [null, topic, [group]]}], id],
        "2": [[sender]],
        "3": created,
        "10": text,
        "11": normalized,
        "34": fields.positional_field(58).and_then(|field| match field {
            Pblite::Bool(value) => Some(*value),
            _ => None,
        }),
    }]);
    let bytes = serde_json::to_vec(&provider).ok()?;
    let provider = Pblite::parse(&bytes).ok()?;
    let mut message = mapped_message(Fields::new(&provider), true).ok()??;
    let fields: Vec<_> = annotations.iter().map(Fields::new).collect();
    project_links(&mut message, &fields, text);
    Some((message, created))
}

pub(super) fn query_message(fields: Fields<'_, '_>) -> Result<Option<Value>, ProviderIngressError> {
    let text = fields.text(10).unwrap_or_default();
    let annotations = fields.repeated(11);
    let Some(mut message) = mapped_message(fields, true)? else {
        return Ok(None);
    };
    if message["isDeleted"] != true {
        project_links(&mut message, &annotations, text);
    }
    Ok(Some(message))
}

fn project_links(message: &mut Value, annotations: &[Fields<'_, '_>], text: &str) {
    let links = links::map(annotations, text);
    if !links.is_empty() {
        message["links"] = json!(links);
    }
}

fn highlight(value: &Pblite<'_>) -> bool {
    let Some(row) = value.array() else {
        return false;
    };
    row.first().and_then(Pblite::integer) == Some(8)
        && row
            .get(7)
            .and_then(Pblite::array)
            .and_then(|value| value.first())
            .and_then(Pblite::integer)
            == Some(13)
}

fn date(raw: Option<&str>) -> Result<Option<i64>, OperationFailure> {
    raw.map(|value| {
        parse_deadline(value)
            .map(|date| date.timestamp_micros())
            .map_err(|_| invalid())
    })
    .transpose()
}

fn valid_token(value: &str) -> bool {
    (1..=MAX_TOKEN_BYTES).contains(&value.len()) && !value.chars().any(char::is_control)
}

fn invalid() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

fn decoding() -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(
            json!({"type":"decoding","message":"The search response could not be read."}),
        ),
    }
}
