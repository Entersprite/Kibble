mod fence;
mod wire;

use super::{
    GoogleLiveSession, ProviderDelivery,
    history::{identifier, require_conversation},
    labels::{self, Label, Requests, failure},
    star_event,
    writes::group_id,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, RequestStart, Session,
            encode_reply, journal,
            provider::{
                commands::{storage_failure, until_deadline},
                ledger, media,
                query::unchanged_since,
                seconds,
            },
            provider_failure,
            records::equivalent,
            refusal,
            runtime::now,
        },
    },
    storage::{ColumnValue, Error, ProjectionQuery, Storage},
};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use prost_reflect::DynamicMessage;
use serde_json::{Value, json};
use std::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use tokio::sync::{Mutex, watch};

pub struct MessageLabelRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    conversation: String,
    member: String,
    change: Option<Change>,
    lane: Arc<Mutex<()>>,
    claimed: Cell<bool>,
    _permit: Arc<()>,
}

struct Change {
    operation: String,
    thread: String,
    message: String,
    label: Label,
    applied: bool,
}

impl MessageLabelRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (record, provider) = host.provider_target(request, context, at)?;
        let (conversation, change) = if request.operation == "getMessagePins" {
            (identifier(&request.payload["conversationID"])?, None)
        } else {
            let (label, desired) = match request.operation.as_str() {
                "setMessagePinned" => (Label::Pin, "pinned"),
                "setMessageStarred" => (Label::Star, "starred"),
                _ => return Err(failure("invalidRequest")),
            };
            let address = &request.payload["address"];
            let operation = identifier(&request.payload["operationID"])?;
            if operation.len() > 128 {
                return Err(failure("invalidRequest"));
            }
            (
                identifier(&address["conversation"])?,
                Some(Change {
                    operation: operation.into(),
                    thread: identifier(&address["thread"])?.into(),
                    message: identifier(&address["message"])?.into(),
                    label,
                    applied: request.payload[desired]
                        .as_bool()
                        .ok_or_else(|| failure("invalidRequest"))?,
                }),
            )
        };
        if group_id(conversation).is_none() {
            return Err(failure("invalidRequest"));
        }
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        require_conversation(binding, conversation)?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|status| status.channel_changes().borrow().map(|link| link.channel))
            .ok_or_else(overloaded)?;
        if let Some(change) = &change {
            let intent = request
                .canonical_intent(record.id)
                .map_err(|_| provider_failure())?;
            let saved = binding
                .database
                .write(|storage| ledger::reserve(storage, &change.operation, &intent, seconds(at)))
                .map_err(storage_failure)?;
            if let Some(result) = ledger::recorded(saved)? {
                return encode_reply(request.header.clone(), Ok(result))
                    .map(RequestStart::Reply)
                    .map_err(|_| provider_failure());
            }
        }
        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let lane = runtime.mutation_lanes.lane(conversation, None);
        Ok(RequestStart::MessageLabels(Box::new(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            conversation: conversation.into(),
            member: record.self_id,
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
                .map(|status| status.channel_changes())
                .ok_or_else(overloaded)
        })();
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
        let result = if result.is_err() && self.claimed.get() {
            self.mark_unknown(scope);
            Err(failure("operationUnknown"))
        } else {
            result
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
        require_conversation(binding, &self.conversation)?;
        Ok(binding)
    }

    async fn execute<C: CookieStore>(
        &self,
        wire: &mut Requests<'_, '_, C>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let _lane = self.lane.lock().await;
        if !caller_present() {
            return Err(overloaded());
        }
        let group = group_id(&self.conversation).ok_or_else(|| failure("invalidRequest"))?;
        if let Some(change) = &self.change {
            if let Some(result) = self.mutate(wire, &group, change, &caller_present).await? {
                return Ok(result);
            }
        }
        for _ in 0..3 {
            let baseline = self.capture(wire.scope)?;
            let can_modify = wire
                .permission(&self.conversation, &self.member, &group)
                .await?;
            let mut pins = wire.list(&self.conversation, &group, can_modify).await?;
            if self.change.is_none() && !caller_present() {
                return Err(overloaded());
            }
            if self.commit(wire.scope, &baseline, &mut pins)? {
                return Ok(pins);
            }
        }
        Err(overloaded())
    }

    async fn mutate<C: CookieStore>(
        &self,
        wire: &mut Requests<'_, '_, C>,
        group: &DynamicMessage,
        change: &Change,
        caller_present: impl Fn() -> bool,
    ) -> Result<Option<Value>, OperationFailure> {
        let (baseline, result) = {
            let mut host = wire.scope.host().map_err(|_| overloaded())?;
            let binding = self.binding(&mut host)?;
            binding
                .database
                .read(|storage| {
                    Ok((
                        fence::Fence::capture(storage, &self.provider.account, &self.conversation)?,
                        ledger::read(storage, &change.operation)?,
                    ))
                })
                .map_err(storage_failure)?
        };
        if let Some(result) = ledger::recorded(Some(result))? {
            return Ok(Some(result));
        }
        if change.label == Label::Pin
            && !wire
                .permission(&self.conversation, &self.member, group)
                .await?
        {
            return Err(failure("notAuthorized"));
        }
        let address = labels::address(&self.conversation, &change.thread, &change.message)
            .ok_or_else(labels::decoding)?;
        wire.message(&address).await?;
        if !caller_present() {
            return Err(overloaded());
        }
        let evidence = json!({"messages":[{"id":change.message}],"members":[{"id":self.member}]});
        {
            let mut host = wire.scope.host().map_err(|_| overloaded())?;
            let binding = self.binding(&mut host)?;
            let claimed = binding
                .database
                .write(|storage| {
                    if !baseline.permits(storage, &self.conversation, &evidence)? {
                        return Ok(false);
                    }
                    ledger::claim(storage, &change.operation)?;
                    Ok(true)
                })
                .map_err(storage_failure)?;
            if !claimed {
                return Err(overloaded());
            }
            self.claimed.set(true);
        }
        wire.label(address.clone(), change.label, change.applied)
            .await?;
        if change.label == Label::Star {
            let baseline = {
                let mut host = wire.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?
                    .database
                    .read(|storage| journal::checkpoint(storage, &self.provider.account))
                    .map_err(storage_failure)?
            };
            let updated = wire.message(&address).await?;
            let fields = super::proto::fields(updated).map_err(|_| labels::decoding())?;
            if super::stars::is_starred(&crate::pblite::Fields::new(&fields)) != change.applied {
                return Err(failure("operationUnknown"));
            }
            return self.commit_star(wire.scope, change, &baseline).map(Some);
        }
        Ok(None)
    }

    fn capture(&self, scope: &GoogleLiveSession<'_>) -> Result<fence::Fence, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?
            .database
            .read(|storage| {
                fence::Fence::capture(storage, &self.provider.account, &self.conversation)
            })
            .map_err(storage_failure)
    }

    fn commit(
        &self,
        scope: &GoogleLiveSession<'_>,
        baseline: &fence::Fence,
        pins: &mut Value,
    ) -> Result<bool, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let binding = self.binding(&mut host)?;
        let Some(changed) = binding
            .database
            .read(|storage| {
                if !baseline.permits(storage, &self.conversation, pins)? {
                    return Ok(None);
                }
                labels::retain_visible(storage, pins)?;
                Ok(Some(read_cached(storage, &self.conversation)?))
            })
            .map_err(storage_failure)?
        else {
            return Ok(false);
        };
        if let Some(change) = &self.change {
            let target = pins["messages"].as_array().and_then(|messages| {
                messages.iter().find(|message| {
                    message["id"]
                        .as_str()
                        .is_some_and(|id| equivalent(id, &change.message))
                })
            });
            if target.is_some() != change.applied
                || target.is_some_and(|row| {
                    row["threadID"]
                        .as_str()
                        .is_none_or(|id| !equivalent(id, &change.thread))
                })
            {
                return Err(failure("operationUnknown"));
            }
        }
        let mut saved = pins.clone();
        saved["canModify"] = json!(false);
        let frames = (changed.as_ref() != Some(&saved))
            .then(|| {
                serde_json::to_vec(&json!({
                    "type":"messagePinsLoaded","conversationID":self.conversation,"pins":saved
                }))
            })
            .transpose()
            .map_err(|_| provider_failure())?;
        let events: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-pins:{}", uuid::Uuid::new_v4());
        let at = now();
        host.commit_provider_with(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &events,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            at,
            |storage| {
                media::index_pins(storage, &self.conversation, pins, seconds(at))?;
                if let Some(change) = &self.change {
                    ledger::succeed(storage, &change.operation, pins)?;
                }
                Ok(())
            },
        )
        .map_err(|_| provider_failure())?;
        Ok(true)
    }

    fn commit_star(
        &self,
        scope: &GoogleLiveSession<'_>,
        change: &Change,
        baseline: &EventCursor,
    ) -> Result<Value, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let binding = self.binding(&mut host)?;
        let event = star_event(
            &self.conversation,
            &change.thread,
            &change.message,
            change.applied,
        );
        let valid = binding
            .database
            .read(|storage| {
                unchanged_since(storage, baseline, |seen| match seen["type"].as_str() {
                    Some("gap") => true,
                    Some("messageStarChanged") => {
                        seen["starred"] != event["starred"]
                            && ["conversation", "thread", "message"].iter().all(|key| {
                                seen["address"][key]
                                    .as_str()
                                    .zip(event["address"][key].as_str())
                                    .is_some_and(|(a, b)| equivalent(a, b))
                            })
                    }
                    Some("messageDeleted") => seen["id"]
                        .as_str()
                        .is_some_and(|id| equivalent(id, &change.message)),
                    _ => false,
                })
            })
            .map_err(storage_failure)?;
        if !valid {
            return Err(failure("operationUnknown"));
        }
        let frame = serde_json::to_vec(&event).map_err(|_| provider_failure())?;
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-star:{}", uuid::Uuid::new_v4());
        let value = json!({});
        host.commit_provider_with(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &[&frame],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now(),
            |storage| ledger::succeed(storage, &change.operation, &value),
        )
        .map_err(|_| provider_failure())?;
        Ok(value)
    }

    fn mark_unknown(&self, scope: &GoogleLiveSession<'_>) {
        if let Some(change) = &self.change {
            let _ = scope.host().ok().and_then(|mut host| {
                let (_, binding) = host.provider_binding(&self.provider).ok()?;
                binding
                    .database
                    .write(|storage| ledger::mark_unknown(storage, &change.operation))
                    .ok()
            });
        }
    }
}

fn read_cached(storage: &Storage<'_>, conversation: &str) -> Result<Option<Value>, Error> {
    let mut cached = None;
    storage.read_projection(ProjectionQuery::Pins(conversation.as_bytes()), |mut row| {
        row.visit(|_, cell| {
            let ColumnValue::Text(json) = cell else {
                return Err(Error::Codec);
            };
            cached = Some(serde_json::from_slice(json).map_err(|_| Error::Codec)?);
            Ok(())
        })
    })?;
    Ok(cached)
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}
