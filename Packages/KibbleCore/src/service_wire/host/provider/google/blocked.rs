use super::{
    GoogleLiveSession,
    labels::{Requests, failure},
    message_read::group,
    profiles::read_profiles,
    proto,
    recovery::build_header,
};
use crate::{
    channel_host::Ticket,
    channel_http::{BatchRequest, CookieStore, GoogleRpc, batch_answer},
    pblite::{Fields, Value as Pb},
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, RequestStart, Session,
            encode_reply, journal,
            provider::{
                commands::{storage_failure, until_deadline},
                ledger,
                query::unchanged_since,
                seconds,
            },
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
    storage::{Error, Storage},
};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use tokio::sync::{Mutex, watch};

const MAX_ROWS: usize = 4096;
const ROOMS: &str = "abmOGd";
const UNBLOCK_ROOM: &str = "BFhA9d";

#[derive(Clone, Copy)]
enum Kind {
    People,
    Conversations,
}

pub struct BlockedRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    kind: Kind,
    change: Option<Unblock>,
    claimed: Cell<bool>,
    _permit: Arc<()>,
}

struct Unblock {
    id: String,
    operation: String,
    lane: Arc<Mutex<()>>,
}

struct Entry {
    id: String,
    name: String,
    user: Option<DynamicMessage>,
}

struct ReadFence {
    cursor: EventCursor,
    changes: watch::Receiver<()>,
}

impl ReadFence {
    fn current(&self, store: &Storage<'_>) -> Result<bool, Error> {
        if self.changes.has_changed().unwrap_or(true) {
            return Ok(false);
        }
        unchanged_since(store, &self.cursor, changed)
    }
}

impl BlockedRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (account, provider) = host.provider_target(request, context, at)?;
        let fields = request.payload.as_object().ok_or_else(invalid)?;
        let (kind, target) = match request.operation.as_str() {
            "getBlockedPeople" => (Kind::People, None),
            "getBlockedConversations" => (Kind::Conversations, None),
            "unblockPerson" => (Kind::People, Some("person")),
            "unblockConversation" => (Kind::Conversations, Some("conversation")),
            _ => return Err(invalid()),
        };
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let status = binding.runtime.as_ref().ok_or_else(overloaded)?;
        if matches!(kind, Kind::Conversations) && !status.supports_batch() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let channel = status
            .channel_changes()
            .borrow()
            .map(|link| link.channel)
            .ok_or_else(overloaded)?;
        let mut change = None;
        if let Some(field) = target {
            let id = fields
                .get(field)
                .and_then(Value::as_str)
                .filter(|id| usable_id(id))
                .ok_or_else(invalid)?;
            if match kind {
                Kind::People => equivalent(id, &account.self_id),
                Kind::Conversations => group(id).is_none(),
            } {
                return Err(invalid());
            }
            let operation = fields
                .get("operationID")
                .and_then(Value::as_str)
                .filter(|id| (1..=128).contains(&id.len()))
                .ok_or_else(invalid)?;
            let intent = request
                .canonical_intent(account.id)
                .map_err(|_| provider_failure())?;
            let saved = binding
                .database
                .write(|store| ledger::reserve(store, operation, &intent, seconds(at)))
                .map_err(storage_failure)?;
            if let Some(result) = ledger::recorded(saved)? {
                return encode_reply(request.header.clone(), Ok(result))
                    .map(RequestStart::Reply)
                    .map_err(|_| provider_failure());
            }
            change = Some(Unblock {
                id: id.into(),
                operation: operation.into(),
                lane: status.blocked_changes.clone(),
            });
        }
        Ok(RequestStart::Blocked(Box::new(Self {
            header: request.header.clone(),
            deadline: request.deadline,
            channel,
            kind,
            change,
            _permit: host.provider_work(&provider.account)?,
            provider,
            claimed: Cell::new(false),
        })))
    }

    pub(in crate::service_wire::host) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, owner: &ProviderHandle) -> bool {
        self.provider.account == owner.account && self.provider.ticket == owner.ticket
    }

    pub(in crate::service_wire::host) fn is_write(&self) -> bool {
        self.change.is_some()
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
        caller_present: impl Fn() -> bool,
    ) -> Result<Vec<u8>, EndpointError> {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .runtime
                .as_ref()
                .map(|status| status.channel_changes())
                .ok_or_else(overloaded)
        })();
        let mut session = Requests {
            scope,
            api,
            cookies,
            shutdown: shutdown.clone(),
        };
        let result = match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => Err(overloaded()),
                _ = connection.wait_for(|link| link.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
                result = self.execute(&mut session, caller_present) => result,
            },
        };
        let result = match (&self.change, result) {
            (Some(change), Err(_)) if self.claimed.get() => {
                if let Ok(mut host) = scope.host() {
                    if let Ok((_, binding)) = host.provider_binding(&self.provider) {
                        let _ = binding
                            .database
                            .write(|store| ledger::mark_unknown(store, &change.operation));
                    }
                }
                Err(failure("operationUnknown"))
            }
            (_, result) => result,
        };
        encode_reply(self.header, result)
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|status| status.channel_changes().borrow().map(|link| link.channel));
        if channel != Some(self.channel) {
            return Err(overloaded());
        }
        Ok(binding)
    }

    async fn execute<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let Some(change) = &self.change else {
            return self.read(session, true).await.map(|(rows, _)| value(rows));
        };
        let _lane = change.lane.lock().await;
        if !caller_present() {
            return Err(overloaded());
        }
        let saved = {
            let mut host = session.scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .database
                .read(|store| ledger::read(store, &change.operation))
                .map_err(storage_failure)?
        };
        if let Some(result) = ledger::recorded(Some(saved))? {
            return Ok(result);
        }
        let (rows, fence) = self.read(session, false).await?;
        let current = rows.iter().find(|entry| equivalent(&entry.id, &change.id));
        if !caller_present() {
            return Err(overloaded());
        }
        let (mut rows, fence) = if let Some(current) = current {
            {
                let mut host = session.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?
                    .database
                    .write(|store| {
                        if !fence.current(store)? {
                            return Ok(false);
                        }
                        ledger::claim(store, &change.operation)?;
                        Ok(true)
                    })
                    .map_err(storage_failure)?
                    .then_some(())
                    .ok_or_else(overloaded)?;
            }
            self.claimed.set(true);
            self.kind.unblock(session, current).await?;
            self.read(session, false).await?
        } else {
            (rows, fence)
        };
        if rows.iter().any(|row| equivalent(&row.id, &change.id)) {
            return Err(decoding());
        }
        if matches!(self.kind, Kind::People) {
            names(session, &mut rows).await;
        }
        if !self.claimed.get() && !caller_present() {
            return Err(overloaded());
        }
        let result = value(rows);
        let mut host = session.scope.host().map_err(|_| overloaded())?;
        let binding = self.binding(&mut host)?;
        binding
            .database
            .write(|store| {
                if !fence.current(store)? {
                    return Ok(false);
                }
                if !self.claimed.get() {
                    ledger::claim(store, &change.operation)?;
                }
                ledger::succeed(store, &change.operation, &result)?;
                Ok(true)
            })
            .map_err(storage_failure)?
            .then_some(())
            .ok_or_else(overloaded)?;
        binding
            .runtime
            .as_mut()
            .ok_or_else(overloaded)?
            .invalidate_directory();
        Ok(result)
    }

    async fn read<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        resolve_names: bool,
    ) -> Result<(Vec<Entry>, ReadFence), OperationFailure> {
        for _ in 0..3 {
            let fence = {
                let mut host = session.scope.host().map_err(|_| overloaded())?;
                let binding = self.binding(&mut host)?;
                let changes = binding
                    .runtime
                    .as_ref()
                    .ok_or_else(overloaded)?
                    .directory_changes
                    .subscribe();
                let cursor = binding
                    .database
                    .read(|store| journal::checkpoint(store, &self.provider.account))
                    .map_err(storage_failure)?;
                ReadFence { cursor, changes }
            };
            let mut rows = match self.kind {
                Kind::People => people(session).await?,
                Kind::Conversations => rooms(session).await?,
            };
            if fence.changes.has_changed().unwrap_or(true) {
                continue;
            }
            if resolve_names && matches!(self.kind, Kind::People) {
                names(session, &mut rows).await;
            }
            let mut host = session.scope.host().map_err(|_| overloaded())?;
            let valid = self
                .binding(&mut host)?
                .database
                .read(|store| fence.current(store))
                .map_err(storage_failure)?;
            if valid {
                return Ok((rows, fence));
            }
        }
        Err(overloaded())
    }
}

impl Kind {
    async fn unblock<C: CookieStore>(
        self,
        session: &mut Requests<'_, '_, C>,
        current: &Entry,
    ) -> Result<(), OperationFailure> {
        match self {
            Kind::People => {
                let request = proto::build(
                    "BlockEntityRequest",
                    [
                        (1, Wire::Message(current.user.clone().ok_or_else(decoding)?)),
                        (3, Wire::Bool(false)),
                        (4, Wire::Bool(false)),
                        (100, Wire::Message(build_header())),
                    ],
                );
                // A fresh list can confirm the desired state after a lost reply.
                let _ = session
                    .call("block_entity", "BlockEntityResponse", request, true)
                    .await;
            }
            Kind::Conversations => {
                let (kind, _, raw) = group(&current.id).ok_or_else(decoding)?;
                let kind = if kind == 1 { 2 } else { 5 };
                batch(
                    session,
                    UNBLOCK_ROOM,
                    json!([null, [current.id, raw, kind], false, false]),
                )
                .await?;
            }
        }
        Ok(())
    }
}

async fn people<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
) -> Result<Vec<Entry>, OperationFailure> {
    let mut response = session
        .call(
            "list_blocked_users",
            "ListBlockedUsersResponse",
            proto::build(
                "ListBlockedUsersRequest",
                [(100, Wire::Message(build_header()))],
            ),
            true,
        )
        .await?;
    let users = match response.take_field_by_number(1) {
        Some(Wire::List(users)) if users.len() <= MAX_ROWS => users,
        None => return Ok(Vec::new()),
        _ => return Err(decoding()),
    };
    let mut seen = BTreeSet::new();
    users
        .into_iter()
        .map(|user| {
            let Wire::Message(mut user) = user else {
                return Err(decoding());
            };
            let Some(Wire::String(id)) = user.take_field_by_number(1) else {
                return Err(decoding());
            };
            if !usable_id(&id) || !seen.insert(identity(&id)) {
                return Err(decoding());
            }
            let clean = proto::build(
                "UserId",
                [(1, Wire::String(id.clone()))]
                    .into_iter()
                    .chain(user.take_field_by_number(2).map(|kind| (2, kind))),
            );
            Ok(Entry {
                id,
                name: String::new(),
                user: Some(clean),
            })
        })
        .collect()
}

async fn names<C: CookieStore>(session: &mut Requests<'_, '_, C>, rows: &mut [Entry]) {
    for batch in rows.chunks_mut(100) {
        let ids: Vec<_> = batch.iter().map(|entry| entry.id.clone()).collect();
        let Ok(profiles) = read_profiles(
            session.api,
            session.cookies,
            session.shutdown.clone(),
            session.scope.xsrf_token,
            &ids,
        )
        .await
        else {
            break;
        };
        let names: BTreeMap<_, _> = profiles
            .members
            .iter()
            .filter_map(|profile| {
                let name = profile["displayName"]
                    .as_str()
                    .filter(|name| name.len() <= 4096)?;
                Some((identity(profile["id"].as_str()?), name))
            })
            .collect();
        for row in batch {
            if let Some(name) = names.get(&identity(&row.id)) {
                row.name = (*name).into();
            }
        }
    }
}

async fn rooms<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
) -> Result<Vec<Entry>, OperationFailure> {
    let value = batch(session, ROOMS, json!([])).await?;
    let bytes = serde_json::to_vec(&value).map_err(|_| decoding())?;
    let row = Pb::parse(&bytes).map_err(|_| decoding())?;
    let fields = Fields::new(&row);
    if fields.values(1).any(|value| value.array().is_none()) {
        return Err(decoding());
    }
    let rows = fields.repeated(1);
    if rows.len() > MAX_ROWS {
        return Err(decoding());
    }
    let mut seen = BTreeSet::new();
    rows.into_iter()
        .map(|row| {
            let id = row
                .nested(1)
                .and_then(|group| group.text(1))
                .filter(|id| usable_id(id) && group(id).is_some())
                .ok_or_else(decoding)?;
            let name = row.text(2).unwrap_or_default();
            if !seen.insert(identity(id))
                || name.len() > 4096
                || row.values(2).any(|field| field.text().is_none())
            {
                return Err(decoding());
            }
            Ok(Entry {
                id: id.into(),
                name: name.into(),
                user: None,
            })
        })
        .collect()
}

async fn batch<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    rpc: &str,
    payload: Value,
) -> Result<Vec<Value>, OperationFailure> {
    let reply = session
        .api
        .call_batch(
            BatchRequest {
                rpc,
                source: "/app/home",
                payload,
            },
            session.cookies,
            session.shutdown.clone(),
        )
        .await
        .map_err(|_| provider_failure())?;
    if reply.status != 200 {
        return Err(provider_failure());
    }
    batch_answer(&reply.body, rpc).ok_or_else(decoding)
}

fn value(rows: Vec<Entry>) -> Value {
    Value::Array(
        rows.into_iter()
            .map(|row| json!({"id":row.id,"name":row.name}))
            .collect(),
    )
}

fn changed(event: &Value) -> bool {
    event["type"] == "gap"
        || (event["type"] == "resourceSyncChanged"
            && event["syncStatus"]["resource"] == "directory"
            && event["syncStatus"]["phase"] == "catchingUp")
}

fn usable_id(id: &str) -> bool {
    (1..=4096).contains(&id.len())
}
fn invalid() -> OperationFailure {
    failure("invalidRequest")
}
fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}
fn decoding() -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(json!({
            "type":"decoding","message":"The provider returned invalid blocked-list data.",
        })),
    }
}
