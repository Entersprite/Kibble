mod send;
mod wire;

pub(in crate::service_wire::host) use send::SendDraft;

use super::{
    GoogleLiveSession,
    labels::Requests,
    message_read::group,
    unsent::{
        Address, identifier,
        wire::{Collection, Scope, delete, wire_id},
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
                commands::{birth, storage_failure, until_deadline},
                fields::Fields,
                ledger,
                query::unchanged_since,
                seconds,
            },
            provider_failure,
            records::equivalent,
            refusal,
            runtime::now,
        },
        parse_deadline,
    },
    storage::{Error, OperationBirth},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use serde_json::{Value, json};
use std::{
    boxed::Box,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use tokio::sync::{Mutex, watch};

pub struct DraftRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    address: Option<Address>,
    cursor: Option<String>,
    change: Option<Change>,
    claimed: Cell<bool>,
    _permit: Arc<()>,
}

struct Change {
    operation: String,
    previous: Option<Value>,
    body: Option<Value>,
    lane: Arc<Mutex<()>>,
}

impl DraftRequest {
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
        let (address, cursor, change) = if request.operation == "writeSyncedDraft" {
            let operation = fields.text("operationID").map_err(|_| invalid())?;
            if operation.len() > 128
                || !operation.starts_with("op1:")
                || !matches!(birth(operation), OperationBirth::Timed(_))
            {
                return Err(invalid());
            }
            let fields = fields.object("change").map_err(|_| invalid())?;
            let address = parse_address(fields.value("address").ok_or_else(invalid)?)?;
            let previous = fields.value("previous");
            if previous.is_some_and(|snapshot| !valid_snapshot(snapshot, &address)) {
                return Err(invalid());
            }
            let body = fields.value("body");
            if let Some(body) = body {
                let body = Fields::new(body).map_err(|_| invalid())?;
                WriteContext::for_draft(body)
                    .draft_content(body, &address.conversation)
                    .ok_or_else(invalid)?;
            } else if previous.is_none() {
                return Err(invalid());
            }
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
            let lane = status
                .mutation_lanes
                .lane(&address.conversation, address.thread.as_deref());
            (
                Some(address),
                None,
                Some(Change {
                    operation: operation.into(),
                    previous: previous.cloned(),
                    body: body.cloned(),
                    lane,
                }),
            )
        } else {
            (
                fields.value("address").map(parse_address).transpose()?,
                optional_id(fields, "cursor")?.map(String::from),
                None,
            )
        };
        Ok(RequestStart::SyncedDrafts(Box::new(Self {
            header: request.header.clone(),
            channel,
            deadline: request.deadline,
            address,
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

    fn scope(&self) -> Scope<'_> {
        Scope {
            provider: &self.provider,
            channel: self.channel,
            collection: Collection::Drafts(self.address.as_ref()),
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
        let connection = self.scope().connection(scope);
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
                value = self.execute(&mut wire, caller_present) => value,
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
}

impl Scope<'_> {
    pub(super) async fn read_drafts<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        cursor: Option<&str>,
    ) -> Result<(wire::DraftPage, EventCursor), OperationFailure> {
        let (page, fence) = self.page(session, cursor).await?;
        Ok((wire::DraftPage::decode(page)?, fence))
    }
}

impl DraftRequest {
    async fn execute<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let scope = self.scope();
        let (Some(change), Some(address)) = (&self.change, &self.address) else {
            return scope
                .read_drafts(session, self.cursor.as_deref())
                .await
                .map(|(page, _)| page.value());
        };
        let _lane = change.lane.lock().await;
        if !caller_present() {
            return Err(overloaded());
        }
        let saved = {
            let mut host = session.scope.host().map_err(|_| overloaded())?;
            scope
                .binding(&mut host)?
                .database
                .read(|storage| ledger::read(storage, &change.operation))
                .map_err(storage_failure)?
        };
        if let Some(result) = ledger::recorded(Some(saved))? {
            return Ok(result);
        }
        let body = if let Some(body) = change.body.as_ref() {
            let fields = Fields::new(body).map_err(|_| invalid())?;
            let mut context = WriteContext::for_draft(fields);
            context
                .resolve_mentions(
                    session.api,
                    session.cookies,
                    session.shutdown.clone(),
                    session.scope.xsrf_token,
                )
                .await;
            let text = fields.text("text").map_err(|_| invalid())?;
            let (annotations, reference) = context
                .draft_content(fields, &address.conversation)
                .ok_or_else(invalid)?;
            Some((text, annotations, reference))
        } else {
            None
        };
        let (page, fence) = scope.read_drafts(session, None).await?;
        let current = page.single()?;
        let immediate = if body.is_none() && current.is_none() {
            Some(true)
        } else if !matches_snapshot(change.previous.as_ref(), current.as_ref())
            || (body.is_some()
                && current
                    .as_ref()
                    .is_some_and(|row| row["canRestore"] == false))
        {
            Some(false)
        } else if let (Some(body), Some(current)) = (&change.body, &current) {
            equal_body(body, &current["body"]).then_some(true)
        } else {
            None
        };
        if !caller_present() {
            return Err(overloaded());
        }
        if let Some(applied) = immediate {
            let result = write_result(applied, current);
            scope.claim(session.scope, &change.operation, &fence, Some(&result))?;
            return Ok(result);
        }

        let creating = current.is_none();
        let record = match &current {
            Some(row) => row["id"]["record"]
                .as_str()
                .ok_or_else(wire::decoding)?
                .into(),
            None => new_record_id()?,
        };
        let id = wire_id(address, &record).ok_or_else(invalid)?;
        scope.claim(session.scope, &change.operation, &fence, None)?;
        self.claimed.set(true);
        let (applied, current, fence) = if let Some((text, annotations, reference)) = body {
            let token = uuid::Uuid::new_v4().to_string().to_ascii_uppercase();
            let echo =
                wire::save(session, creating, &id, text, annotations, reference, &token).await?;
            let confirms = |row: &Value| confirms_save(row, &record, &token, text);
            let current = if echo.as_ref().is_some_and(confirms) {
                let mut host = session.scope.host().map_err(|_| overloaded())?;
                scope.current(&mut host, &fence)?
            } else {
                false
            };
            if current {
                (true, echo, fence)
            } else {
                let (page, fence) = scope.read_drafts(session, None).await?;
                let row = page.single()?;
                let applied = row.as_ref().is_some_and(confirms);
                let competing_create =
                    creating && row.as_ref().is_some_and(|row| !same_record(row, &record));
                if !(applied || competing_create) {
                    return Err(wire::decoding());
                }
                (applied, row, fence)
            }
        } else {
            let _ = delete(session, id).await;
            let (page, fence) = scope.read_drafts(session, None).await?;
            let row = page.single()?;
            if row.as_ref().is_some_and(|row| same_record(row, &record)) {
                return Err(wire::decoding());
            }
            (true, row, fence)
        };
        let result = write_result(applied, current);
        let mut host = session.scope.host().map_err(|_| overloaded())?;
        scope
            .binding(&mut host)?
            .database
            .write(|storage| {
                if !unchanged_since(storage, &fence, |event| scope.affects(event))? {
                    return Err(Error::Unknown);
                }
                ledger::succeed(storage, &change.operation, &result)
            })
            .map_err(storage_failure)?;
        Ok(result)
    }
}

impl Scope<'_> {
    fn claim(
        &self,
        scope: &GoogleLiveSession<'_>,
        operation: &str,
        fence: &EventCursor,
        immediate: Option<&Value>,
    ) -> Result<(), OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?
            .database
            .write(|storage| {
                if !unchanged_since(storage, fence, |event| self.affects(event))? {
                    return Ok(false);
                }
                ledger::claim(storage, operation)?;
                if let Some(result) = immediate {
                    ledger::succeed(storage, operation, result)?;
                }
                Ok(true)
            })
            .map_err(storage_failure)?
            .then_some(())
            .ok_or_else(overloaded)
    }
}

pub(super) fn parse_address(value: &Value) -> Result<Address, OperationFailure> {
    let fields = Fields::new(value).map_err(|_| invalid())?;
    let conversation = optional_id(fields, "conversation")?.ok_or_else(invalid)?;
    group(conversation).ok_or_else(invalid)?;
    Ok(Address {
        conversation: conversation.into(),
        thread: optional_id(fields, "thread")?.map(String::from),
    })
}

pub(super) fn valid_snapshot(value: &Value, address: &Address) -> bool {
    (|| {
        let fields = Fields::new(value).ok()?;
        let id = fields.object("id").ok()?;
        let body = fields.object("body").ok()?;
        let quote = &value["body"]["content"]["quote"];
        Some(
            address.matches(id.value("address")?)
                && optional_id(id, "record").ok()?.is_some()
                && optional_id(fields, "changeToken").is_ok()
                && fields.boolean("canRestore").ok()?.is_some()
                && fields.time("modifiedAt").is_ok()
                && body.text("text").is_ok()
                && (quote.is_null()
                    || quote["conversation"]
                        .as_str()
                        .is_some_and(|from| equivalent(from, &address.conversation))),
        )
    })()
    .unwrap_or_default()
}

pub(super) fn optional_id<'a>(
    fields: Fields<'a>,
    key: &str,
) -> Result<Option<&'a str>, OperationFailure> {
    let id = fields.optional_text(key).map_err(|_| invalid())?;
    if id.is_some_and(|value| !identifier(value)) {
        return Err(invalid());
    }
    Ok(id)
}

pub(super) fn matches_snapshot(previous: Option<&Value>, current: Option<&Value>) -> bool {
    let (Some(previous), Some(current)) = (previous, current) else {
        return previous.is_none() && current.is_none();
    };
    let Some(id) = previous["id"]["record"].as_str() else {
        return false;
    };
    if !same_record(current, id) {
        return false;
    }
    match current["changeToken"].as_str() {
        Some(token) => previous["changeToken"]
            .as_str()
            .is_some_and(|old| equivalent(old, token)),
        None => {
            let date = |row: &Value| {
                row["modifiedAt"].as_str().and_then(|value| {
                    parse_deadline(value)
                        .ok()
                        .and_then(|value| crate::service_wire::encode_deadline(value).ok())
                })
            };
            previous["changeToken"].is_null()
                && previous["canRestore"] == true
                && current["canRestore"] == true
                && date(previous) == date(current)
                && equal_body(&previous["body"], &current["body"])
        }
    }
}

fn equal_body(left: &Value, right: &Value) -> bool {
    let list_eq = |left: &Value, right: &Value| {
        left.as_array().map_or(&[][..], |values| values.as_slice())
            == right.as_array().map_or(&[][..], |values| values.as_slice())
    };
    left["text"]
        .as_str()
        .zip(right["text"].as_str())
        .is_some_and(|(left, right)| equivalent(left, right))
        && list_eq(&left["mentions"], &right["mentions"])
        && ["formatting", "customEmoji"]
            .iter()
            .all(|key| list_eq(&left["content"][key], &right["content"][key]))
        && ["quote", "forwarded", "forwardSource"]
            .iter()
            .all(|key| left["content"][key] == right["content"][key])
}

pub(super) fn same_record(row: &Value, record: &str) -> bool {
    row["id"]["record"]
        .as_str()
        .is_some_and(|id| equivalent(id, record))
}

fn write_result(applied: bool, current: Option<Value>) -> Value {
    let mut result = json!({"applied":applied});
    if let Some(current) = current {
        result["current"] = current;
    }
    result
}

fn confirms_save(row: &Value, record: &str, token: &str, text: &str) -> bool {
    same_record(row, record)
        && row["changeToken"] == token
        && row["body"]["text"]
            .as_str()
            .is_some_and(|body| equivalent(body, text))
}

pub(super) fn new_record_id() -> Result<String, OperationFailure> {
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|_| provider_failure())?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

pub(super) fn invalid() -> OperationFailure {
    failure("invalidRequest")
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}
