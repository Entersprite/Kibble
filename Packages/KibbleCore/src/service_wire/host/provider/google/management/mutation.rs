mod app_direct;
mod card;
mod direct;
mod metadata;
mod wire;

use super::super::{
    GoogleLiveSession, ProviderDelivery,
    history::identifier,
    labels::{Requests, failure},
    writes::group_id,
};
use super::{
    GroupView, affects, apps, conversion, current_channel, email, invalid, mapping, overloaded,
    preview::visible_snippets, scope_retired, webhooks, wire::Group,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, RequestStart, Session,
            encode_reply, journal, projection,
            provider::{
                commands::{storage_failure, until_deadline},
                fields::{self, Fields},
                ledger, media,
                query::unchanged_since,
                seconds,
            },
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
    storage::{ConversationWrite as ConversationStorageWrite, Error, Storage},
};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use prost_reflect::DynamicMessage;
use serde_json::{Value, json};
use std::{boxed::Box, collections::BTreeSet, format, string::String, sync::Arc, vec::Vec};
use tokio::sync::{Mutex, watch};

pub struct ConversationWrite {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    operation: String,
    viewer: String,
    change: Change,
    lane: Arc<Mutex<()>>,
    claimed: Cell<bool>,
    _permit: Arc<()>,
}

enum Change {
    Create(Draft),
    Direct(String),
    AppDirect {
        source: String,
        app: String,
        group: Box<DynamicMessage>,
    },
    Card(Box<card::CardAction>),
    Edit(Box<Edit>),
}

struct Draft {
    kind: DraftKind,
    name: String,
    description: String,
    invites: Vec<String>,
}

#[derive(Clone, Copy)]
enum DraftKind {
    Space,
    Group,
}

impl DraftKind {
    fn token(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Group => "groupDirectMessage",
        }
    }

    fn provider_type(self) -> i32 {
        match self {
            Self::Space => 4,
            Self::Group => 3,
        }
    }
}

struct Edit {
    id: String,
    group: DynamicMessage,
    revision: Option<String>,
    mutation: Mutation,
}

enum Mutation {
    Metadata(metadata::Patch),
    Convert(conversion::Conversion),
    Email(email::Change),
    Webhook(webhooks::Change),
    App { id: String, change: apps::Change },
    Add(Vec<String>),
    Own(Own),
    Person { id: String, change: Person },
}

enum PreparedEdit<'a> {
    Metadata(metadata::Update),
    Convert(Value),
    Email(email::Write),
    Webhook(webhooks::Write),
    App(&'a str, apps::Change),
    Membership,
}

enum Own {
    Join,
    RequestJoin,
    Accept,
    Decline,
    Leave,
    Block,
    Delete,
}

enum Person {
    Remove,
    Role(i32, &'static str),
    Approve,
    Reject,
    Block(bool),
}

impl Mutation {
    fn decode(value: &Value) -> Result<Self, OperationFailure> {
        let tag = value["type"].as_str().ok_or_else(invalid)?;
        if let Some(patch) = metadata::Patch::decode(tag, value)? {
            return Ok(Self::Metadata(patch));
        }
        let member = || identifier(&value["member"]).map(String::from);
        let own = match tag {
            apps::ADD | apps::REMOVE => {
                let change = if tag == apps::ADD {
                    apps::Change::Add
                } else {
                    apps::Change::Remove
                };
                return Ok(Self::App {
                    id: apps::app_id(&value["member"])?.into(),
                    change,
                });
            }
            tag if webhooks::ACTIONS.contains(&tag) => {
                return webhooks::Change::decode(tag, value).map(Self::Webhook);
            }
            conversion::ACTION => return conversion::Conversion::decode(value).map(Self::Convert),
            email::GENERATE => return Ok(Self::Email(email::Change::Generate)),
            email::DELIVERY => {
                let enabled = value["enabled"].as_bool().ok_or_else(invalid)?;
                return Ok(Self::Email(email::Change::Delivery(enabled)));
            }
            "addPeople" => {
                let ids = member_ids(&value["members"])?;
                return if ids.is_empty() {
                    Err(invalid())
                } else {
                    Ok(Self::Add(ids))
                };
            }
            "join" => Own::Join,
            "requestJoin" => Own::RequestJoin,
            "acceptInvitation" => Own::Accept,
            "declineInvitation" => Own::Decline,
            "leave" => Own::Leave,
            "block" => Own::Block,
            "deleteSpace" => Own::Delete,
            tag @ ("removePerson" | "setRole" | "approveRequest" | "rejectRequest"
            | "blockPerson" | "unblockPerson") => {
                let change = match tag {
                    "removePerson" => Person::Remove,
                    "approveRequest" => Person::Approve,
                    "rejectRequest" => Person::Reject,
                    "blockPerson" | "unblockPerson" => Person::Block(tag == "blockPerson"),
                    _ => match value["role"]["type"].as_str() {
                        Some("member") => Person::Role(3, "member"),
                        Some("owner") => Person::Role(4, "owner"),
                        Some("manager") => Person::Role(6, "manager"),
                        Some(_) => return Err(refusal(Failure::UnsupportedOperation)),
                        None => return Err(invalid()),
                    },
                };
                return Ok(Self::Person {
                    id: member()?,
                    change,
                });
            }
            _ => return Err(refusal(Failure::UnsupportedOperation)),
        };
        Ok(Self::Own(own))
    }

    fn action(&self) -> &'static str {
        match self {
            Self::Metadata(patch) => patch.action(),
            Self::Convert(_) => conversion::ACTION,
            Self::Email(change) => change.action(),
            Self::Webhook(change) => change.action(),
            Self::App { change, .. } => change.action(),
            Self::Add(_) => "addPeople",
            Self::Own(Own::Join) => "join",
            Self::Own(Own::RequestJoin) => "requestJoin",
            Self::Own(Own::Accept) => "acceptInvitation",
            Self::Own(Own::Decline) => "declineInvitation",
            Self::Own(Own::Leave) => "leave",
            Self::Own(Own::Block) => "block",
            Self::Own(Own::Delete) => "deleteSpace",
            Self::Person {
                change: Person::Remove,
                ..
            } => "removePerson",
            Self::Person {
                change: Person::Role(_, _),
                ..
            } => "setRole",
            Self::Person {
                change: Person::Approve,
                ..
            } => "approveRequest",
            Self::Person {
                change: Person::Reject,
                ..
            } => "rejectRequest",
            Self::Person {
                change: Person::Block(true),
                ..
            } => "blockPerson",
            Self::Person {
                change: Person::Block(false),
                ..
            } => "unblockPerson",
        }
    }

    fn removes_conversation(&self) -> bool {
        matches!(
            self,
            Self::Own(Own::Leave | Own::Decline | Own::Block | Own::Delete)
        )
    }

    fn relevant_members(&self, viewer: &str) -> BTreeSet<String> {
        let mut members = BTreeSet::from([identity(viewer)]);
        match self {
            Self::Person { id, .. } => {
                members.insert(identity(id));
            }
            Self::Add(ids) => members.extend(ids.iter().map(|id| identity(id))),
            Self::App { id, .. } => {
                members.insert(identity(id));
            }
            _ => {}
        }
        members
    }
}

impl Draft {
    fn decode(value: &Value, viewer: &str) -> Result<Self, OperationFailure> {
        let kind = match value["kind"].as_str() {
            Some("space") => DraftKind::Space,
            Some("groupDirectMessage") => DraftKind::Group,
            Some(_) => return Err(refusal(Failure::UnsupportedOperation)),
            None => return Err(invalid()),
        };
        if value["access"]["type"] != "restricted" {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let name = value["name"].as_str().ok_or_else(invalid)?;
        let description = value["description"].as_str().ok_or_else(invalid)?;
        let invites: Vec<_> = member_ids(&value["members"])?
            .into_iter()
            .filter(|id| !equivalent(id, viewer))
            .collect();
        if (matches!(kind, DraftKind::Space) && name.trim().is_empty())
            || (matches!(kind, DraftKind::Group) && invites.len() < 2)
        {
            return Err(invalid());
        }
        Ok(Self {
            kind,
            name: name.into(),
            description: description.into(),
            invites,
        })
    }
}

impl ConversationWrite {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        session: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (account, provider) = host.provider_target(request, session, at)?;
        let operation = identifier(&request.payload["operationID"])?;
        if operation.len() > 128 {
            return Err(invalid());
        }
        let change = match request.operation.as_str() {
            "openDirectConversation" => {
                let peer = identifier(&request.payload["memberID"])?;
                if equivalent(&account.self_id, peer) {
                    return Err(invalid());
                }
                Change::Direct(peer.into())
            }
            "openConversationApp" => {
                let source = identifier(&request.payload["conversationID"])?;
                let group = group_id(source).ok_or_else(invalid)?;
                let app = apps::app_id(&request.payload["appID"])?;
                Change::AppDirect {
                    source: source.into(),
                    app: app.into(),
                    group: Box::new(group),
                }
            }
            "invokeCardAction" => Change::Card(Box::new(card::CardAction::decode(
                &request.payload["action"],
            )?)),
            "createConversation" => {
                Change::Create(Draft::decode(&request.payload["draft"], &account.self_id)?)
            }
            _ => {
                let id = identifier(&request.payload["conversationID"])?;
                let group = group_id(id).ok_or_else(invalid)?;
                let revision = match &request.payload["expectedRevision"] {
                    Value::Null => None,
                    value => Some(
                        value
                            .as_str()
                            .filter(|revision| revision.len() <= 1024)
                            .ok_or_else(invalid)?
                            .into(),
                    ),
                };
                let mutation = Mutation::decode(&request.payload["mutation"])?;
                Change::Edit(Box::new(Edit {
                    id: id.into(),
                    group,
                    revision,
                    mutation,
                }))
            }
        };
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let channel = current_channel(binding).ok_or_else(overloaded)?;
        if matches!(change, Change::AppDirect { .. })
            && !binding
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.supports_batch())
        {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let intent = request
            .canonical_intent(account.id)
            .map_err(|_| provider_failure())?;
        let saved = binding
            .database
            .write(|storage| ledger::reserve(storage, operation, &intent, seconds(at)))
            .map_err(storage_failure)?;
        if let Some(value) = ledger::recorded(saved)? {
            return encode_reply(request.header.clone(), Ok(value))
                .map(RequestStart::Reply)
                .map_err(|_| provider_failure());
        }
        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let lane = match &change {
            Change::Create(_) => runtime.mutation_lanes.lane("", None),
            Change::Direct(peer) | Change::AppDirect { app: peer, .. } => runtime
                .mutation_lanes
                .lane(&format!("direct-peer:{peer}"), None),
            Change::Card(card) => runtime.mutation_lanes.lane(&card.conversation, None),
            Change::Edit(edit) => runtime.mutation_lanes.lane(&edit.id, None),
        };
        Ok(RequestStart::WriteConversation(Box::new(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            operation: operation.into(),
            viewer: account.self_id,
            change,
            lane,
            claimed: Cell::new(false),
            _permit: permit,
        })))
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
        caller_present: impl Fn() -> bool,
    ) -> Result<Vec<u8>, EndpointError> {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .runtime
                .as_ref()
                .map(|runtime| runtime.channel_changes())
                .ok_or_else(overloaded)
        })();
        let mut requests = Requests {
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
                result = self.execute(&mut requests, caller_present) => result,
            },
        };
        let result = if result.is_err() && self.claimed.get() {
            let _ = self.mark_unknown(scope);
            Err(failure("operationUnknown"))
        } else {
            result
        };
        encode_reply(self.header, result)
    }

    async fn execute(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let _lane = self.lane.lock().await;
        if !caller_present() {
            return Err(overloaded());
        }
        let existing = self.recorded(requests.scope)?;
        if let Some(value) = existing {
            return Ok(value);
        }
        match &self.change {
            Change::Create(draft) => {
                self.claim(requests.scope, |_| Ok(true))?;
                let result = requests.create_conversation(draft, &self.viewer).await?;
                let event = updated(&result["conversation"]);
                self.commit(requests.scope, result, Some(event), false)
            }
            Change::Direct(peer) => self.open_direct(requests, peer, caller_present).await,
            Change::AppDirect { source, app, group } => {
                self.open_app_direct(requests, source, app, group, caller_present)
                    .await
            }
            Change::Card(card) => {
                self.invoke_card_action(requests, card, caller_present)
                    .await
            }
            Change::Edit(edit) => self.edit(requests, edit, caller_present).await,
        }
    }

    async fn edit(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        edit: &Edit,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let members = edit.mutation.relevant_members(&self.viewer);
        let baseline = self.snapshot(requests.scope, &edit.id)?;
        let before = baseline.view(requests, edit, &self.viewer).await?;
        if let Some(revision) = &edit.revision {
            if before.group.revision().as_ref() != Some(revision) {
                return Err(stale_revision());
            }
        }
        edit.authorize(requests, &before, &self.viewer).await?;
        let prepared = match &edit.mutation {
            Mutation::Metadata(patch) => {
                PreparedEdit::Metadata(patch.prepare(requests, edit, &before).await?)
            }
            Mutation::Convert(change) => {
                let fresh = edit.fresh_joined_group(requests, &before).await?;
                PreparedEdit::Convert(change.payload(&edit.id, &fresh)?)
            }
            Mutation::Email(change) => PreparedEdit::Email(
                change
                    .prepare(requests, &edit.group, &edit.id, &before)
                    .await?,
            ),
            Mutation::Webhook(change) => {
                PreparedEdit::Webhook(change.prepare(requests, &edit.id).await?)
            }
            Mutation::App { id, change } => {
                change.prepare(requests, &edit.group, &edit.id, id).await?;
                PreparedEdit::App(id, *change)
            }
            _ => PreparedEdit::Membership,
        };
        if !caller_present() {
            return Err(overloaded());
        }
        self.claim(requests.scope, |storage| {
            baseline.unchanged(storage, &edit.id, &members)
        })?;
        let failures = match &prepared {
            PreparedEdit::Metadata(update) => {
                update.send(requests, edit).await?;
                Vec::new()
            }
            PreparedEdit::Convert(payload) => {
                conversion::submit(requests, payload.clone()).await?;
                Vec::new()
            }
            PreparedEdit::Email(email) => {
                email.send(requests, &edit.group, &edit.id).await?;
                Vec::new()
            }
            PreparedEdit::Webhook(write) => {
                write.send(requests, &edit.id).await?;
                Vec::new()
            }
            PreparedEdit::App(id, change) => {
                change.send(requests, &edit.group, &edit.id, id).await?;
                Vec::new()
            }
            PreparedEdit::Membership => edit.dispatch(requests, &self.viewer).await?,
        };
        if edit.mutation.removes_conversation() {
            let was_joined = before.group.state == 2;
            let mut after = before.details();
            after["membership"] = json!({"type":"unknown"});
            after["allowedActions"] = json!([]);
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let binding = self.binding(&mut host)?;
            let safe = binding
                .database
                .read(|storage| {
                    unchanged_since(storage, &baseline.cursor, |event| {
                        membership_update(event, &edit.id, baseline.row.as_ref())
                    })
                })
                .map_err(storage_failure)?;
            if !safe {
                return Err(failure("operationUnknown"));
            }
            let event = was_joined.then(|| removed(&edit.id));
            return self.commit_locked(&mut host, self.result(after, &failures), event, false);
        }

        for _ in 0..3 {
            let refreshed = self.snapshot(requests.scope, &edit.id)?;
            let after = refreshed.view(requests, edit, &self.viewer).await?;
            if let PreparedEdit::Metadata(update) = &prepared {
                update.confirm(&after.group)?;
            }
            edit.confirm(&after, &failures)?;
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let stable = self
                .binding(&mut host)?
                .database
                .read(|storage| {
                    if matches!(
                        edit.mutation,
                        Mutation::Convert(_)
                            | Mutation::Email(_)
                            | Mutation::Webhook(_)
                            | Mutation::App { .. }
                    ) && !unchanged_since(storage, &baseline.cursor, |event| {
                        scope_retired(event, &edit.id)
                    })? {
                        return Ok(None);
                    }
                    refreshed.unchanged(storage, &edit.id, &members).map(Some)
                })
                .map_err(storage_failure)?;
            let stable = stable.ok_or_else(|| failure("operationUnknown"))?;
            if stable {
                let restore = after.group.state == 2 && before.group.state != 2;
                let event = if after.group.state == 2 {
                    Some(updated(&after.conversation))
                } else if before.group.state == 2 {
                    Some(removed(&edit.id))
                } else {
                    None
                };
                return self.commit_locked(
                    &mut host,
                    self.result(after.details(), &failures),
                    event,
                    restore,
                );
            }
        }
        Err(overloaded())
    }

    fn result(&self, details: Value, failures: &[String]) -> Value {
        json!({"operationID":self.operation, "details":details, "failedMembers":failures, "isConfirmed":true})
    }

    fn recorded(&self, scope: &GoogleLiveSession<'_>) -> Result<Option<Value>, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let operation = self
            .binding(&mut host)?
            .database
            .read(|storage| ledger::read(storage, &self.operation))
            .map_err(storage_failure)?;
        ledger::recorded(Some(operation))
    }

    fn snapshot(
        &self,
        scope: &GoogleLiveSession<'_>,
        id: &str,
    ) -> Result<Snapshot, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let binding = self.binding(&mut host)?;
        let discovered = binding
            .runtime
            .as_ref()
            .ok_or_else(overloaded)?
            .discovered_spaces
            .contains(&identity(id));
        binding
            .database
            .read(|storage| {
                Ok(Snapshot {
                    cursor: journal::checkpoint(storage, &self.provider.account)?,
                    row: projection::conversation_row(storage, id)?,
                    discovered,
                })
            })
            .map_err(storage_failure)
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        if current_channel(binding) == Some(self.channel) {
            Ok(binding)
        } else {
            Err(overloaded())
        }
    }

    fn claim(
        &self,
        scope: &GoogleLiveSession<'_>,
        current: impl FnOnce(&Storage<'_>) -> Result<bool, Error>,
    ) -> Result<(), OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let claimed = self
            .binding(&mut host)?
            .database
            .write(|storage| {
                if !current(storage)? {
                    return Ok(false);
                }
                ledger::claim(storage, &self.operation)?;
                Ok(true)
            })
            .map_err(storage_failure)?;
        if !claimed {
            return Err(overloaded());
        }
        self.claimed.set(true);
        Ok(())
    }

    fn commit(
        &self,
        scope: &GoogleLiveSession<'_>,
        value: Value,
        event: Option<Value>,
        restore: bool,
    ) -> Result<Value, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        self.commit_locked(&mut host, value, event, restore)
    }

    fn commit_locked(
        &self,
        host: &mut ControlHost,
        value: Value,
        event: Option<Value>,
        restore: bool,
    ) -> Result<Value, OperationFailure> {
        self.commit_events(host, value, event.as_slice(), restore)
    }

    fn commit_events(
        &self,
        host: &mut ControlHost,
        mut value: Value,
        events: &[Value],
        restore: bool,
    ) -> Result<Value, OperationFailure> {
        self.binding(host)?;
        let frames = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| provider_failure())?;
        let event_frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-conversation-write:{}", uuid::Uuid::new_v4());
        let at = now();
        host.commit_provider_with(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &event_frames,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            at,
            |storage| {
                if restore {
                    let row = events
                        .iter()
                        .find_map(|event| event.get("conversation"))
                        .ok_or(Error::Codec)?;
                    let conversation = Fields::new(row)?;
                    let id = conversation.text("id")?.as_bytes();
                    if !storage.may_restore_conversation(id, None)? {
                        fields::write_conversation(
                            storage,
                            conversation,
                            ConversationStorageWrite::Restore,
                        )?;
                        media::index_profile(storage, id, false, seconds(at))?;
                    }
                }
                if let Some(details) = value.get_mut("details") {
                    let messages = visible_snippets(storage, details, seconds(at))?;
                    media::index_query_messages(
                        storage,
                        &json!({"messages":messages}),
                        seconds(at),
                    )?;
                }
                ledger::succeed(storage, &self.operation, &value)
            },
        )
        .map_err(|_| provider_failure())?;
        Ok(value)
    }

    fn mark_unknown(&self, scope: &GoogleLiveSession<'_>) -> Result<(), OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        binding
            .database
            .write(|storage| ledger::mark_unknown(storage, &self.operation))
            .map_err(storage_failure)?;
        Ok(())
    }
}

struct Snapshot {
    cursor: EventCursor,
    row: Option<Value>,
    discovered: bool,
}

impl Snapshot {
    fn unchanged(
        &self,
        storage: &Storage<'_>,
        id: &str,
        members: &BTreeSet<String>,
    ) -> Result<bool, Error> {
        unchanged_since(storage, &self.cursor, |event| {
            affects(event, id, self.row.as_ref(), members)
        })
    }

    async fn view(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        edit: &Edit,
        viewer: &str,
    ) -> Result<GroupView, OperationFailure> {
        requests
            .group_view(
                &edit.group,
                &edit.id,
                viewer,
                self.row.clone(),
                self.discovered,
            )
            .await
    }
}

impl Edit {
    async fn fresh_joined_group(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        before: &GroupView,
    ) -> Result<Group, OperationFailure> {
        let fresh = requests
            .group_details(&self.group, &self.id)
            .await?
            .ok_or_else(super::wire::decoding)?;
        if fresh.state != 2 {
            return Err(refusal(Failure::NotAuthorized));
        }
        if before
            .group
            .revision()
            .is_some_and(|revision| fresh.revision() != Some(revision))
        {
            return Err(stale_revision());
        }
        Ok(fresh)
    }

    async fn authorize(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        before: &GroupView,
        viewer: &str,
    ) -> Result<(), OperationFailure> {
        let allowed = match &self.mutation {
            Mutation::Person { id, change } => {
                self.permits_person(requests, before, viewer, id, change)
                    .await?
            }
            _ => before.actions.contains(self.mutation.action()),
        };
        if allowed {
            Ok(())
        } else {
            Err(refusal(Failure::NotAuthorized))
        }
    }

    async fn permits_person(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        before: &GroupView,
        viewer: &str,
        id: &str,
        change: &Person,
    ) -> Result<bool, OperationFailure> {
        if before.group.state != 2 {
            return Ok(false);
        }
        let Some(target) = requests
            .addressed_membership(&self.id, id)
            .await?
            .filter(|row| row.human())
        else {
            return Ok(false);
        };
        let other = !target.is(viewer);
        if matches!(change, Person::Block(_)) {
            return Ok(other && matches!(target.state, 1 | 2));
        }
        let owner = if !other {
            target.joined_owner()
        } else if before.caps.grants(2) || target.role == 4 {
            requests
                .addressed_membership(&self.id, viewer)
                .await?
                .is_some_and(|row| row.joined_owner())
        } else {
            false
        };
        let self_role =
            owner && !other && requests.other_owner(&self.group, &self.id, viewer).await?;
        let view = mapping::participant(
            &target,
            &super::wire::Profiles::default(),
            viewer,
            &before.caps,
            owner,
            self_role,
        );
        let allowed = view["allowedActions"].as_array().is_some_and(|actions| {
            actions
                .iter()
                .any(|action| action == self.mutation.action())
        });
        Ok(allowed
            && match change {
                Person::Role(_, role) => view["allowedRoles"]
                    .as_array()
                    .is_some_and(|roles| roles.iter().any(|candidate| candidate["type"] == *role)),
                _ => true,
            })
    }

    fn confirm(&self, after: &GroupView, failed: &[String]) -> Result<(), OperationFailure> {
        if !failed.is_empty() {
            return Ok(());
        }
        let confirmed = match &self.mutation {
            Mutation::Convert(change) => return change.confirm(&after.group),
            Mutation::Email(_) => email::joined_space(after),
            Mutation::Webhook(_) => after.group.state == 2,
            Mutation::App { .. } => after.group.state == 2,
            Mutation::Own(Own::Join | Own::Accept) => after.group.state == 2,
            Mutation::Own(Own::RequestJoin) => matches!(after.group.state, 2 | 6),
            _ => true,
        };
        if confirmed {
            Ok(())
        } else {
            Err(failure("operationUnknown"))
        }
    }
}

fn stale_revision() -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(
            json!({"type":"unknown","message":"This conversation changed. Reload before saving."}),
        ),
    }
}

fn updated(row: &Value) -> Value {
    json!({"type":"conversationUpdated","conversation":row})
}

fn removed(id: &str) -> Value {
    json!({"type":"conversationRemoved","conversationID":id})
}

fn membership_update(event: &Value, id: &str, previous: Option<&Value>) -> bool {
    let scoped = |value: &Value| {
        value
            .as_str()
            .is_some_and(|candidate| equivalent(candidate, id))
    };
    match event["type"].as_str() {
        Some("conversationUpdated" | "conversationClassified") => {
            scoped(&event["conversation"]["id"])
        }
        Some("membersChanged") => scoped(&event["conversationID"]),
        Some("conversationsChanged") => event["conversations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| scoped(&row["id"])))
            .is_some_and(|row| {
                previous.is_none_or(|old| {
                    ["kind", "members", "title", "avatarURL", "memberCount"]
                        .into_iter()
                        .any(|key| row[key] != old[key])
                })
            }),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || scoped(&event["scope"]["conversationID"])
        }
        _ => false,
    }
}

fn member_ids(value: &Value) -> Result<Vec<String>, OperationFailure> {
    let mut seen = BTreeSet::new();
    let ids = value.as_array().ok_or_else(invalid)?;
    let mut result = Vec::with_capacity(ids.len());
    for id in ids {
        let id = identifier(id)?;
        if seen.insert(identity(id)) {
            result.push(id.into());
        }
    }
    Ok(result)
}
