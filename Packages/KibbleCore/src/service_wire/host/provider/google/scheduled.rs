mod plan;
mod wire;

use plan::{edit_plan, move_plan, new_plan};

use super::{
    GoogleLiveSession,
    drafts::{
        invalid, matches_snapshot, new_record_id, optional_id, parse_address, same_record,
        valid_snapshot,
    },
    labels::{Requests, failure},
    unsent::{
        Address,
        wire::{Collection, Record, Scope, delete, overloaded, wire_id, write},
    },
    writes::WriteContext,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request,
        host::{
            ControlHost, EndpointError, ProviderHandle, RequestStart, Session, encode_reply,
            provider::{
                commands::{authorize, storage_failure, until_deadline},
                fields::Fields,
                forward::ForwardAddress,
                ledger,
                query::unchanged_since,
                seconds,
            },
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
        parse_deadline,
    },
};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use serde_json::{Value, json};
use std::{boxed::Box, collections::BTreeSet, string::String, sync::Arc, vec::Vec};
use tokio::sync::{Mutex, watch};

const MAX_TARGET_PAGES: usize = 128;

pub struct ScheduledRequest {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    provider: ProviderHandle,
    channel: Ticket,
    cursor: Option<String>,
    change: Option<Change>,
    claimed: Cell<bool>,
    _permit: Arc<()>,
}

struct Change {
    operation: String,
    address: Address,
    queue: String,
    kind: Kind,
    lane: Arc<Mutex<()>>,
}

enum Kind {
    Create {
        command: Value,
        delivery: DateTime<Utc>,
        draft: Option<Value>,
    },
    Edit(Value),
    Reschedule(DateTime<Utc>),
    Cancel,
    SendNow,
}

impl ScheduledRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (account, provider) = host.provider_target(request, context, at)?;
        let fields = Fields::new(&request.payload).map_err(|_| invalid())?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let status = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let channel = status
            .channel_changes()
            .borrow()
            .map(|link| link.channel)
            .ok_or_else(overloaded)?;
        let mut cursor = None;
        let mut change = None;
        if request.operation == "getScheduledMessages" {
            cursor = optional_id(fields, "cursor")?.map(String::from);
        } else {
            let operation = fields.text("operationID").map_err(|_| invalid())?;
            if !(1..=128).contains(&operation.len()) {
                return Err(invalid());
            }
            let (address, queue, kind) = decode_change(request, fields)?;
            let intent = request
                .canonical_intent(account.id)
                .map_err(|_| provider_failure())?;
            let saved = binding
                .database
                .write(|storage| ledger::reserve(storage, operation, &intent, seconds(at)))
                .map_err(storage_failure)?;
            if let Some(result) = ledger::recorded(saved)? {
                return encode_reply(request.header.clone(), Ok(result))
                    .map(RequestStart::Reply)
                    .map_err(|_| provider_failure());
            }
            if kind.time().is_some_and(|time| time <= at) {
                return Err(invalid());
            }
            let lane = status
                .mutation_lanes
                .lane(&address.conversation, address.thread.as_deref());
            change = Some(Change {
                operation: operation.into(),
                address,
                queue,
                kind,
                lane,
            });
        }
        Ok(RequestStart::Scheduled(Box::new(Self {
            header: request.header.clone(),
            deadline: request.deadline,
            channel,
            cursor,
            change,
            claimed: Cell::new(false),
            _permit: host.provider_work(&provider.account)?,
            provider,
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

    pub(in crate::service_wire::host) fn is_write(&self) -> bool {
        self.change.is_some()
    }

    fn scope<'a>(&'a self, collection: Collection<'a>) -> Scope<'a> {
        Scope {
            provider: &self.provider,
            channel: self.channel,
            collection,
        }
    }

    pub(in crate::service_wire::host) async fn run(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Vec<u8>, EndpointError> {
        let connection = self.scope(Collection::Scheduled(None)).connection(scope);
        let mut wire = Requests {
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
                result = self.execute(&mut wire, caller_present) => result,
            },
        };
        let result = match (&self.change, result) {
            (Some(change), Err(_)) if self.claimed.get() => {
                if let Ok(mut host) = scope.host() {
                    if let Ok((_, binding)) = host.provider_binding(&self.provider) {
                        let _ = binding
                            .database
                            .write(|storage| ledger::mark_unknown(storage, &change.operation));
                    }
                }
                Err(failure("operationUnknown"))
            }
            (_, result) => result,
        };
        encode_reply(self.header, result)
    }

    async fn execute<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let Some(change) = &self.change else {
            let scope = self.scope(Collection::Scheduled(None));
            let (page, _) = scope.page(session, self.cursor.as_deref()).await?;
            let messages = page
                .records
                .iter()
                .map(|record| wire::View::decode(record).map(|row| row.value))
                .collect::<Result<Vec<_>, _>>()?;
            let mut reply = json!({"messages":messages});
            if let Some(cursor) = page.cursor {
                reply["nextCursor"] = json!(cursor);
            }
            return Ok(reply);
        };
        let _lane = change.lane.lock().await;
        if !caller_present() {
            return Err(overloaded());
        }
        let scope = self.scope(Collection::Scheduled(Some(&change.address.conversation)));
        let saved = {
            let mut host = session.scope.host().map_err(|_| overloaded())?;
            scope
                .binding(&mut host)?
                .database
                .read(|store| ledger::read(store, &change.operation))
                .map_err(storage_failure)?
        };
        if let Some(result) = ledger::recorded(Some(saved))? {
            return Ok(result);
        }
        let id = wire_id(&change.address, &change.queue).ok_or_else(invalid)?;
        let mut draft_proof = None;
        let draft_scope = self.scope(Collection::Drafts(Some(&change.address)));
        let (plan, fence) = if let Kind::Create {
            command,
            delivery,
            draft,
        } = &change.kind
        {
            self.authorized(session.scope, &scope, command)?;
            let plan = new_plan(
                session,
                command,
                &change.address,
                id.clone(),
                *delivery,
                draft.is_some(),
            )
            .await?;
            if let Some(previous) = draft {
                let (current, baseline) = draft_scope
                    .probe_draft(session, self.deadline, now())
                    .await?;
                if current
                    .as_ref()
                    .is_none_or(|current| current["canRestore"] != true)
                    || !matches_snapshot(Some(previous), current.as_ref())
                {
                    return Err(failure("operationConflict"));
                }
                draft_proof = Some(baseline);
            }
            (plan, scope.checkpoint(session.scope)?)
        } else {
            let (record, fence) = lookup(session, &scope, change).await?;
            let record = record.ok_or_else(wire::decoding)?;
            match &change.kind {
                Kind::Cancel | Kind::SendNow => {
                    self.claim(
                        session.scope,
                        change,
                        &scope,
                        &fence,
                        None,
                        caller_present(),
                    )?;
                    let response = if matches!(change.kind, Kind::Cancel) {
                        if !delete(session, id).await? {
                            return Err(wire::decoding());
                        }
                        json!({})
                    } else {
                        wire::send_now(session, &record, id).await?
                    };
                    self.settle(session.scope, change, &scope, None, None, &response)?;
                    return Ok(response);
                }
                Kind::Edit(command) => (edit_plan(session, command, id, record).await?, fence),
                Kind::Reschedule(time) => (move_plan(id, record, *time), fence),
                Kind::Create { .. } => return Err(invalid()),
            }
        };
        let draft_check = draft_proof.as_ref().map(|fence| (&draft_scope, fence));
        self.claim(
            session.scope,
            change,
            &scope,
            &fence,
            draft_check,
            caller_present(),
        )?;
        let mut echo = write(
            session,
            plan.header,
            plan.record,
            plan.mask,
            scope.collection,
        )
        .await?;
        for _ in 0..3 {
            let accepted = match echo.take() {
                Some(record) if scope_current(session.scope, &scope, &fence)? => plan
                    .expected
                    .confirms(&record)
                    .ok()
                    .map(|view| (view, fence.clone())),
                _ => None,
            };
            let (response, scheduled_fence) = match accepted {
                Some(confirmation) => confirmation,
                None => {
                    let (record, fence) = lookup(session, &scope, change).await?;
                    let record = record.ok_or_else(wire::decoding)?;
                    (plan.expected.confirms(&record)?, fence)
                }
            };
            let mut draft_finished = None;
            if draft_proof.is_some() {
                let (current, fence) = draft_scope
                    .probe_draft(session, self.deadline, now())
                    .await?;
                if current
                    .as_ref()
                    .is_some_and(|draft| same_record(draft, &change.queue))
                {
                    return Err(wire::decoding());
                }
                draft_finished = Some(fence);
            }
            if self.settle(
                session.scope,
                change,
                &scope,
                Some(&scheduled_fence),
                draft_finished.as_ref().map(|fence| (&draft_scope, fence)),
                &response,
            )? {
                return Ok(response);
            }
        }
        Err(overloaded())
    }

    fn authorized(
        &self,
        session: &GoogleLiveSession<'_>,
        scope: &Scope<'_>,
        command: &Value,
    ) -> Result<(), OperationFailure> {
        let mut host = session.host().map_err(|_| overloaded())?;
        scope
            .binding(&mut host)?
            .database
            .read(|store| authorize(store, command, seconds(now())))
            .map_err(storage_failure)?
    }

    fn claim(
        &self,
        session: &GoogleLiveSession<'_>,
        change: &Change,
        scope: &Scope<'_>,
        fence: &EventCursor,
        draft: Option<(&Scope<'_>, &EventCursor)>,
        caller_present: bool,
    ) -> Result<(), OperationFailure> {
        if !caller_present {
            return Err(overloaded());
        }
        let at = now();
        if change.kind.time().is_some_and(|time| time <= at) {
            return Err(invalid());
        }
        let mut host = session.host().map_err(|_| overloaded())?;
        scope
            .binding(&mut host)?
            .database
            .write(|store| {
                if !unchanged_since(store, fence, |event| scope.affects(event))?
                    || draft
                        .map(|(scope, fence)| {
                            unchanged_since(store, fence, |event| scope.affects(event))
                        })
                        .transpose()?
                        == Some(false)
                {
                    return Ok(Err(overloaded()));
                }
                if let Kind::Create { command, .. } = &change.kind {
                    if let Err(error) = authorize(store, command, seconds(at))? {
                        return Ok(Err(error));
                    }
                }
                ledger::claim(store, &change.operation)?;
                Ok(Ok(()))
            })
            .map_err(storage_failure)??;
        self.claimed.set(true);
        Ok(())
    }

    fn settle(
        &self,
        session: &GoogleLiveSession<'_>,
        change: &Change,
        scope: &Scope<'_>,
        scheduled: Option<&EventCursor>,
        draft: Option<(&Scope<'_>, &EventCursor)>,
        result: &Value,
    ) -> Result<bool, OperationFailure> {
        let mut host = session.host().map_err(|_| overloaded())?;
        scope
            .binding(&mut host)?
            .database
            .write(|store| {
                for (scope, fence) in scheduled
                    .map(|fence| (scope, fence))
                    .into_iter()
                    .chain(draft)
                {
                    if !unchanged_since(store, fence, |event| scope.affects(event))? {
                        return Ok(false);
                    }
                }
                ledger::succeed(store, &change.operation, result)?;
                Ok(true)
            })
            .map_err(storage_failure)
    }
}

impl Kind {
    fn time(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Create { delivery, .. } | Self::Reschedule(delivery) => Some(*delivery),
            _ => None,
        }
    }
}

fn decode_change(
    request: &Request,
    fields: Fields<'_>,
) -> Result<(Address, String, Kind), OperationFailure> {
    let delivery = || {
        let time = parse_deadline(fields.text("deliveryTime").map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
        (-62_135_596_800..=253_402_300_799)
            .contains(&time.timestamp())
            .then_some(time)
            .ok_or_else(invalid)
    };
    if request.operation == "scheduleMessage" {
        let address = parse_address(
            &json!({"conversation":request.payload["conversation"],"thread":request.payload["thread"]}),
        )?;
        let draft = fields.value("draft");
        let queue = if let Some(draft) = draft {
            if draft["canRestore"] != true || !valid_snapshot(draft, &address) {
                return Err(invalid());
            }
            draft["id"]["record"].as_str().ok_or_else(invalid)?.into()
        } else {
            new_record_id()?
        };
        let command = command(fields, &address, false)?;
        return Ok((
            address,
            queue,
            Kind::Create {
                command,
                delivery: delivery()?,
                draft: draft.cloned(),
            },
        ));
    }
    let id = fields.value("address").ok_or_else(invalid)?;
    let address = parse_address(id)?;
    let queue = optional_id(Fields::new(id).map_err(|_| invalid())?, "queueID")?
        .ok_or_else(invalid)?
        .into();
    let kind = match request.operation.as_str() {
        "editScheduledMessage" => Kind::Edit(command(fields, &address, true)?),
        "rescheduleMessage" => Kind::Reschedule(delivery()?),
        "cancelScheduledMessage" => Kind::Cancel,
        "sendScheduledMessageNow" => Kind::SendNow,
        _ => return Err(invalid()),
    };
    Ok((address, queue, kind))
}

fn command(
    fields: Fields<'_>,
    address: &Address,
    editing: bool,
) -> Result<Value, OperationFailure> {
    let body = fields.object("body").map_err(|_| invalid())?;
    let text = body.text("text").map_err(|_| invalid())?;
    let mut command =
        json!({"type":"sendMessage","text":text,"conversationID":address.conversation});
    for key in ["mentions", "content"] {
        if let Some(value) = body.value(key) {
            command[key] = value.clone();
        }
    }
    if let Some(files) = fields.value("attachments") {
        if editing {
            return Err(invalid());
        }
        let files = files.as_array().ok_or_else(invalid)?;
        let mut seen = BTreeSet::new();
        if !files.iter().all(|file| {
            file["id"]
                .as_str()
                .is_some_and(|id| seen.insert(identity(id)))
        }) {
            return Err(invalid());
        }
        command["attachments"] = json!(files);
    }
    let typed = Fields::new(&command).map_err(|_| invalid())?;
    let source = ForwardAddress::from_command(typed).map_err(|_| invalid())?;
    let has_files = command["attachments"]
        .as_array()
        .is_some_and(|files| !files.is_empty());
    if (source.is_some() && (editing || has_files || !command["content"]["quote"].is_null()))
        || (!editing && !has_files && source.is_none() && text.trim().is_empty())
    {
        return Err(invalid());
    }
    WriteContext::for_draft(typed)
        .scheduled_annotations(typed)
        .ok_or_else(invalid)?;
    WriteContext::scheduled_quote(typed, &address.conversation).ok_or_else(invalid)?;
    Ok(command)
}

async fn lookup<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    scope: &Scope<'_>,
    change: &Change,
) -> Result<(Option<Record>, EventCursor), OperationFailure> {
    for _ in 0..3 {
        let fence = scope.checkpoint(session.scope)?;
        let mut visited = BTreeSet::new();
        let mut cursor = None;
        let result = loop {
            let (page, _) = scope.page(session, cursor.as_deref()).await?;
            if let Some(record) = page.records.into_iter().find(|record| {
                equivalent(&record.id, &change.queue)
                    && change.address.matches(&record.address.value())
            }) {
                break Some(record);
            }
            let Some(next) = page.cursor else {
                break None;
            };
            if visited.len() + 1 >= MAX_TARGET_PAGES || !visited.insert(identity(&next)) {
                return Err(wire::decoding());
            }
            cursor = Some(next);
        };
        if scope_current(session.scope, scope, &fence)? {
            return Ok((result, fence));
        }
    }
    Err(overloaded())
}

fn scope_current(
    session: &GoogleLiveSession<'_>,
    scope: &Scope<'_>,
    fence: &EventCursor,
) -> Result<bool, OperationFailure> {
    let mut host = session.host().map_err(|_| overloaded())?;
    scope.current(&mut host, fence)
}
