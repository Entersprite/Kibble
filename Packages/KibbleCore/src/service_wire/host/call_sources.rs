//! Ephemeral per-device call sources. The serialized account API provides
//! the account revision; the trusted session supplies the device.

pub(super) mod incoming;

use super::{
    ControlHost, EndpointError, ProviderHandle, RequestStart, Session,
    call_driver::{self, Command, JoinRequest, JoinTarget, View},
    encode_reply, journal, projection,
    provider::{commands::until_deadline, google::device_activity::ActivityLink},
    provider_failure,
    records::identity,
    refusal,
    runtime::now,
};
use crate::{
    channel_host::Ticket,
    channel_http::{
        CookieStore, GoogleRpc,
        meet::{MeetingLinks, normalized_code, valid_reference},
        meet_push::Ring,
    },
    service::Failure,
    service_wire::{EventCursor, Header, OperationFailure, Request},
    storage::{Error, ProjectionQuery, Storage},
};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::{Arc, Weak},
    time::Duration,
    vec::Vec,
};
use tokio::{sync::watch, time};
use uuid::Uuid;

const DEVICE_LIMIT: usize = 64;
const CREATE_ID_LIMIT: usize = 1024;

#[derive(Default)]
pub(super) struct Sources {
    devices: BTreeMap<String, Source>,
    directory: Option<(EventCursor, Arc<Vec<Recipient>>)>,
    incoming: incoming::Listener,
}

impl Sources {
    pub(super) fn refresh_observed(
        &mut self,
        storage: &Storage<'_>,
        account: &str,
        viewer: &str,
    ) -> Result<(), Error> {
        if self.directory.is_some() {
            self.refresh(storage, account, viewer)?;
        }
        Ok(())
    }

    fn refresh(&mut self, storage: &Storage<'_>, account: &str, viewer: &str) -> Result<(), Error> {
        let cursor = journal::checkpoint(storage, account)?;
        if self
            .directory
            .as_ref()
            .is_some_and(|(previous, _)| *previous == cursor)
        {
            return Ok(());
        }
        let mut recipients = Vec::new();
        storage.read_projection(
            ProjectionQuery::CallRecipients(viewer.as_bytes()),
            |mut row| {
                let mut recipient = Recipient::default();
                row.visit(|name, value| {
                    let value = projection::text(value)?;
                    match name {
                        b"conversationID" => recipient.conversation_id = value.into(),
                        b"memberID" => recipient.member_id = value.into(),
                        b"displayName" => recipient.display_name = value.into(),
                        _ => return Err(Error::Codec),
                    }
                    Ok(())
                })?;
                if recipient
                    .conversation_id
                    .strip_prefix("dm/")
                    .is_some_and(valid_reference)
                    && valid_reference(&recipient.member_id)
                    && recipient.display_name.len() <= 1024
                {
                    recipients.push(recipient);
                }
                Ok(())
            },
        )?;
        let recipients = Arc::new(recipients);
        for source in self.devices.values() {
            source.view.send_if_modified(|view| {
                if *view.recipients == *recipients {
                    return false;
                }
                view.recipients = recipients.clone();
                view.sequence = view.sequence.saturating_add(1);
                true
            });
        }
        self.directory = Some((cursor, recipients));
        self.check_incoming_recipient();
        Ok(())
    }

    fn source(&mut self, device: &str) -> Result<&mut Source, OperationFailure> {
        let device = identity(device);
        if self.devices.len() >= DEVICE_LIMIT && !self.devices.contains_key(&device) {
            return Err(refusal(Failure::Overloaded));
        }
        Ok(self.devices.entry(device).or_insert_with(|| {
            let source = Source::new(
                self.directory
                    .as_ref()
                    .map(|(_, recipients)| recipients.clone()),
            );
            self.incoming.update_view(&source.view);
            source
        }))
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Recipient {
    #[serde(rename = "conversationID")]
    pub conversation_id: String,
    #[serde(rename = "memberID")]
    pub member_id: String,
    pub display_name: String,
}

pub(super) struct Source {
    pub id: Uuid,
    pub view: watch::Sender<View>,
    waiters: Vec<Weak<()>>,
    previews: Vec<Weak<()>>,
    creation: Weak<()>,
    used: BTreeSet<Uuid>,
    used_calls: BTreeSet<Uuid>,
}

impl Source {
    fn new(recipients: Option<Arc<Vec<Recipient>>>) -> Self {
        let mut view = View::default();
        view.recipients = recipients.unwrap_or_default();
        Self {
            id: Uuid::new_v4(),
            view: watch::Sender::new(view),
            waiters: Vec::new(),
            previews: Vec::new(),
            creation: Weak::new(),
            used: BTreeSet::new(),
            used_calls: BTreeSet::new(),
        }
    }

    fn state(&self, available: bool) -> Value {
        call_driver::state(self.id, &self.view.borrow(), available)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Read<'a> {
    after: Option<&'a str>,
    wait_milliseconds: u64,
}

enum Link {
    Create,
    Preview(String),
    Decline {
        ring: Arc<Ring>,
        source: Uuid,
        view: watch::Receiver<View>,
    },
}

pub struct LinkRequest {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    provider: ProviderHandle,
    connection: Connection,
    link: Link,
    _scope: Arc<()>,
    _work: Arc<()>,
}

pub struct StateWait {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    connection: Connection,
    wait: Duration,
    source: Uuid,
    view: watch::Receiver<View>,
    available: bool,
    _slot: Arc<()>,
}

struct Connection {
    changes: watch::Receiver<Option<ActivityLink>>,
    channel: Ticket,
}

impl Connection {
    async fn retired(&mut self) {
        let _ = self
            .changes
            .wait_for(|link| link.is_none_or(|link| link.channel != self.channel))
            .await;
    }
}

pub(super) fn start(
    host: &mut ControlHost,
    request: &Request,
    context: Session<'_>,
    at: DateTime<Utc>,
) -> Result<RequestStart, OperationFailure> {
    let action = (request.operation == "controlCall")
        .then(|| request.payload["action"].as_str())
        .flatten();
    let starting_direct = matches!(action, Some("start" | "join" | "accept"));
    let responding = matches!(action, Some("accept" | "decline"));
    let listener_control = matches!(action, Some("pause" | "restart"));
    let interaction = matches!(
        request.operation.as_str(),
        "controlCallInteraction" | "performCallActivity" | "inviteCallParticipant"
    );
    let (record, provider) = host.provider_target_with_readiness(
        request,
        context,
        at,
        (request.operation != "controlCall" && !interaction) || starting_direct,
    )?;
    let read = request.operation == "readCallState";
    let mut command = (!responding
        && !listener_control
        && (interaction
            || matches!(
                request.operation.as_str(),
                "joinMeetingCall" | "controlConversationCall" | "controlCall"
            )))
    .then(|| Command::parse(request))
    .transpose()?;
    let available = host.calls.available(context);
    let busy = host.calls.busy(context);
    if (command.is_some() || responding || listener_control) && !available {
        return Err(refusal(Failure::UnsupportedOperation));
    }
    let work = if read
        || listener_control
        || matches!(
            command,
            Some(Command::Mute { .. } | Command::Stop { .. } | Command::Interaction { .. })
        ) {
        None
    } else {
        Some(host.provider_work(&provider.account)?)
    };
    let (_, binding) = host
        .provider_binding(&provider)
        .map_err(|_| refusal(Failure::Overloaded))?;
    let status = binding
        .runtime
        .as_mut()
        .ok_or_else(|| refusal(Failure::Overloaded))?;
    let changes = status.channel_changes();
    if available && (read || starting_direct) {
        binding
            .database
            .read(|storage| {
                status
                    .call_sources
                    .refresh(storage, &provider.account, &record.self_id)
            })
            .map_err(|_| provider_failure())?;
    }
    if read && available {
        // The listener belongs to the provider generation; releasing a client
        // observer does not tear down incoming calls.
        status.call_sources.observe_listener();
    }
    let source = status.call_sources.source(context.device)?;

    if listener_control {
        if uuid(&request.payload["sourceID"])? != source.id {
            return Err(failure("staleCallSource"));
        }
        if !["callID", "recipient", "muted"]
            .iter()
            .all(|key| request.payload[*key].is_null())
        {
            return Err(failure("invalidRequest"));
        }
        if busy || source.view.borrow().incoming.is_some() {
            return Err(failure("deviceBusy"));
        }
        let id = source.id;
        let view = source.view.clone();
        status.call_sources.set_listener(action == Some("restart"));
        return encode_reply(
            request.header.clone(),
            Ok(call_driver::state(id, &view.borrow(), true)),
        )
        .map(RequestStart::Reply)
        .map_err(|_| provider_failure());
    }

    if responding {
        if uuid(&request.payload["sourceID"])? != source.id {
            return Err(failure("staleCallSource"));
        }
        if !request.payload["recipient"].is_null() || !request.payload["muted"].is_null() {
            return Err(failure("invalidRequest"));
        }
        let id = uuid(&request.payload["callID"])?;
        let accept = action == Some("accept");
        if (accept && busy) || source.view.borrow().active() {
            return Err(failure("deviceBusy"));
        }
        let view = source.view.subscribe();
        let source_id = source.id;
        let source = call_driver::SourceBinding::from(&*source);
        let current = changes
            .borrow()
            .ok_or_else(|| refusal(Failure::Overloaded))?
            .channel;
        let offer = status
            .call_sources
            .claim_incoming(id, accept)
            .ok_or_else(|| failure("staleCallSource"))?;
        let permit = work.expect("incoming response holds provider capacity");
        if accept {
            let command = Command::Join {
                id,
                target: JoinTarget::Incoming(Box::new(offer)),
                media: Default::default(),
            };
            let (wait, prepare) = host
                .calls
                .start(context, record, provider, source, command, request)?;
            return Ok(RequestStart::MeetingJoin(Box::new(JoinRequest {
                wait,
                prepare: prepare.expect("accept starts a join"),
                _permit: permit,
            })));
        }
        return Ok(RequestStart::MeetingLink(Box::new(LinkRequest {
            header: request.header.clone(),
            deadline: request.deadline,
            provider,
            connection: Connection {
                changes,
                channel: current,
            },
            link: Link::Decline {
                ring: offer.ring,
                source: source_id,
                view,
            },
            _scope: Arc::new(()),
            _work: permit,
        })));
    }

    if let Some(command) = command.as_mut() {
        if uuid(&request.payload["sourceID"])? != source.id {
            return Err(failure("staleCallSource"));
        }
        if let Command::Join { id, target, .. } = command {
            if let JoinTarget::Direct { recipient, .. } = target {
                let view = source.view.borrow();
                let canonical = view
                    .recipients
                    .iter()
                    .find(|value| {
                        value.conversation_id == recipient.conversation_id
                            && value.member_id == recipient.member_id
                    })
                    .ok_or_else(|| refusal(Failure::NotAuthorized))?;
                *recipient = canonical.clone();
            }
            if source.used_calls.contains(id) {
                return Err(failure("operationConflict"));
            }
            if source.used_calls.len() >= CREATE_ID_LIMIT {
                return Err(refusal(Failure::Overloaded));
            }
            if busy || source.view.borrow().incoming.is_some() {
                return Err(failure("deviceBusy"));
            }
            source.used_calls.insert(*id);
        }
    }
    if let Some(command) = command {
        let source = call_driver::SourceBinding::from(&*source);
        let (wait, prepare) = host
            .calls
            .start(context, record, provider, source, command, request)?;
        return Ok(match prepare {
            Some(prepare) => RequestStart::MeetingJoin(Box::new(JoinRequest {
                wait,
                prepare,
                _permit: work.expect("join holds provider work capacity"),
            })),
            None => RequestStart::WaitCallCommand(Box::new(wait)),
        });
    }
    let channel = changes
        .borrow()
        .ok_or_else(|| refusal(Failure::Overloaded))?
        .channel;
    let connection = Connection { changes, channel };

    if read {
        let read = Read::deserialize(&request.payload).map_err(|_| failure("invalidRequest"))?;
        if read.wait_milliseconds > 20_000 || read.after.is_some_and(|after| after.len() > 128) {
            return Err(failure("invalidRequest"));
        }
        let state = source.state(available);
        if read.after != state["version"].as_str() || read.wait_milliseconds == 0 {
            return encode_reply(request.header.clone(), Ok(state))
                .map(RequestStart::Reply)
                .map_err(|_| provider_failure());
        }
        let slot = take_slot(&mut source.waiters, 8)?;
        return Ok(RequestStart::WaitCallState(Box::new(StateWait {
            header: request.header.clone(),
            deadline: request.deadline,
            connection,
            wait: Duration::from_millis(read.wait_milliseconds),
            source: source.id,
            view: source.view.subscribe(),
            available,
            _slot: slot,
        })));
    };

    let source_id = uuid(&request.payload["sourceID"])?;
    if source_id != source.id {
        return Err(failure("staleCallSource"));
    }
    let work = work.expect("link requests hold provider work capacity");
    let (link, scope) = if request.operation == "createMeetingLink" {
        let request_id = uuid(&request.payload["requestID"])?;
        if source.used.contains(&request_id) {
            return Err(failure("operationConflict"));
        }
        if source.used.len() >= CREATE_ID_LIMIT {
            return Err(refusal(Failure::Overloaded));
        }
        if source.creation.upgrade().is_some() {
            return Err(failure("deviceBusy"));
        }
        source.used.insert(request_id);
        let slot = Arc::new(());
        source.creation = Arc::downgrade(&slot);
        (Link::Create, slot)
    } else {
        if source.view.borrow().active() {
            return Err(failure("deviceBusy"));
        }
        let code = meeting_code(&request.payload["url"])?;
        (
            Link::Preview(code.into()),
            take_slot(&mut source.previews, 4)?,
        )
    };
    Ok(RequestStart::MeetingLink(Box::new(LinkRequest {
        header: request.header.clone(),
        deadline: request.deadline,
        provider,
        connection,
        link,
        _scope: scope,
        _work: work,
    })))
}

impl StateWait {
    pub(super) async fn finish(mut self) -> Result<Vec<u8>, EndpointError> {
        let answer = tokio::select! {
            biased;
            _ = self.connection.retired() => Err(failure("staleCallSource")),
            _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
            changed = self.view.changed() => changed.map_err(|_| failure("accountDisabled"))
                .map(|()| call_driver::state(self.source, &self.view.borrow(), self.available)),
            _ = time::sleep(self.wait) => Ok(call_driver::state(self.source, &self.view.borrow(), self.available)),
        };
        encode_reply(self.header, answer)
    }
}

impl LinkRequest {
    pub(super) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(super) fn belongs_to(&self, other: &ProviderHandle) -> bool {
        self.provider.account == other.account && self.provider.ticket == other.ticket
    }

    pub(super) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(refusal(Failure::Overloaded)))
    }

    pub(super) fn settles(&self) -> bool {
        matches!(self.link, Link::Create | Link::Decline { .. })
    }

    pub(super) async fn run<C: CookieStore>(
        mut self,
        api: &GoogleRpc,
        cookies: &mut C,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Vec<u8>, EndpointError> {
        let mut links = MeetingLinks {
            api,
            cookies,
            shutdown: shutdown.clone(),
        };
        let answer = tokio::select! {
            biased;
            _ = self.connection.retired() => Err(failure("staleCallSource")),
            _ = shutdown.wait_for(|stopped| *stopped) => Err(refusal(Failure::Overloaded)),
            _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
            result = async { match self.link {
                Link::Create => links.create().await.map(Value::String),
                Link::Preview(code) => links.preview(&code).await.map(|title| json!(title)),
                Link::Decline { ring, source, view } => {
                    links.decline(&ring).await.map(|()| call_driver::state(source, &view.borrow(), true))
                }
            } } => result.map_err(|_| provider_failure()),
        };
        encode_reply(self.header, answer)
    }
}

fn take_slot(slots: &mut Vec<Weak<()>>, maximum: usize) -> Result<Arc<()>, OperationFailure> {
    slots.retain(|slot| slot.strong_count() != 0);
    if slots.len() >= maximum {
        return Err(refusal(Failure::Overloaded));
    }
    let slot = Arc::new(());
    slots.push(Arc::downgrade(&slot));
    Ok(slot)
}

pub(super) fn uuid(value: &Value) -> Result<Uuid, OperationFailure> {
    value
        .as_str()
        .filter(|value| value.len() == 36)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| failure("invalidRequest"))
}

pub(super) fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}

pub(super) fn meeting_code(value: &Value) -> Result<&str, OperationFailure> {
    let url = value
        .as_str()
        .filter(|url| {
            url.len() <= 2048
                && Url::parse(url).is_ok_and(|url| {
                    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
                })
        })
        .ok_or_else(|| bad_link("meetingLinkEnvelope"))?;
    normalized_code(url).ok_or_else(|| bad_link("meetingLinkNormalization"))
}

fn bad_link(stage: &str) -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: Some(json!({"callStage":stage})),
    }
}
