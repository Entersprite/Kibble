//! Rust owns the call lease, public snapshot and control admission. The registered
//! platform driver receives only scoped work and reports state after completing it.

mod interaction;
mod signaling;
pub(super) use signaling::SignalDispatch;
pub use signaling::SignalRequest;

use super::{
    ControlHost, EndpointError, GoogleLiveSession, ProviderHandle, Record, Session,
    call_sources::{self, Recipient, Source, incoming::Acceptance},
    encode_reply,
    provider::{commands::until_deadline, google::management::calls as group_calls},
    records::identity,
    refusal,
    runtime::now,
};
use crate::{
    channel_http::{
        CookieStore, GoogleRpc,
        meet::{
            Configuration, JoinResolution, MeetingLinks, device, normalized_code, valid_reference,
        },
    },
    service::Failure,
    service_wire::{Header, OperationFailure, Request},
    storage::Error,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    string::String,
    sync::Arc,
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct Device {
    pub principal: String,
    pub device: String,
}

type Key = (String, String);

impl Device {
    fn key(&self) -> Key {
        (identity(&self.principal), identity(&self.device))
    }
}

fn key(session: Session<'_>) -> Key {
    (identity(session.principal), identity(session.device))
}

#[derive(Default)]
pub(super) struct Broker {
    ports: BTreeMap<Key, Port>,
}

struct Port {
    wake: Box<dyn Fn() + Send>,
    lease: Option<Lease>,
    queued: VecDeque<Work>,
}

impl Port {
    fn cancel(&mut self, code: &str) {
        let Some(lease) = &mut self.lease else { return };
        lease.reject_pending(code);
        if lease.stopping {
            return;
        }
        lease.begin_stop();
        self.queued.clear();
        self.queued.push_back(Work {
            ticket: lease.ticket,
            command: Uuid::new_v4(),
            kind: WorkKind::Stop,
        });
        (self.wake)();
    }

    fn close(&mut self, failed: bool, refusal: &str) {
        let Some(mut lease) = self.lease.take() else {
            return;
        };
        let mut meeting = lease.meeting();
        let was_connected = meeting.phase == Phase::Connected;
        meeting.phase = if failed { Phase::Failed } else { Phase::Ended };
        meeting.admission = None;
        meeting.failure_message =
            failed.then_some(match (meeting.target.is_conversation(), was_connected) {
                (true, true) => "The call ended unexpectedly.",
                (true, false) => "The call could not be connected.",
                (false, true) => "The meeting ended unexpectedly.",
                (false, false) => "The meeting could not be joined.",
            });
        lease.publish(meeting);
        if let Some(waiter) = lease.stop_command.and_then(|id| lease.pending.remove(&id)) {
            let _ = waiter.send(Ok(()));
        }
        lease.reject_pending(refusal);
        self.queued.clear();
    }
}

struct Lease {
    ticket: Uuid,
    provider: ProviderHandle,
    source: Uuid,
    owner: String,
    view: watch::Sender<View>,
    pending: BTreeMap<Uuid, oneshot::Sender<Result<(), OperationFailure>>>,
    stopping: bool,
    stop_command: Option<Uuid>,
    signaling: Option<signaling::SignalSession>,
    invitations: BTreeSet<Uuid>,
    activities: BTreeSet<Uuid>,
}

impl Lease {
    fn begin_stop(&mut self) {
        self.stopping = true;
        if let Some(signaling) = &self.signaling {
            signaling.stop();
        }
    }

    fn meeting(&self) -> Meeting {
        self.view
            .borrow()
            .meeting
            .clone()
            .expect("live lease owns its snapshot")
    }

    fn publish(&self, meeting: Meeting) {
        self.view.send_if_modified(|view| {
            if view.meeting.as_ref() == Some(&meeting) {
                return false;
            }
            view.sequence = view.sequence.saturating_add(1);
            if !meeting.phase.is_active()
                || view.meeting.as_ref().is_none_or(|old| old.id != meeting.id)
            {
                view.participants = None;
                view.interaction = None;
            }
            view.meeting = Some(meeting);
            true
        });
    }

    fn check_metadata(&self, call: Uuid) -> Result<&signaling::SignalSession, Error> {
        if self.stopping
            || !self
                .view
                .borrow()
                .meeting
                .as_ref()
                .is_some_and(|meeting| meeting.id == call && meeting.phase.is_active())
        {
            return Err(Error::StaleAccount);
        }
        self.signaling.as_ref().ok_or(Error::StaleAccount)
    }

    fn reject_pending(&mut self, code: &str) {
        for (_, waiter) in core::mem::take(&mut self.pending) {
            let _ = waiter.send(Err(call_sources::failure(code)));
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct View {
    pub sequence: u64,
    pub meeting: Option<Meeting>,
    pub recipients: Arc<std::vec::Vec<Recipient>>,
    pub incoming: Option<call_sources::incoming::Notice>,
    pub listening: bool,
    pub listener_starting: bool,
    participants: Option<Arc<std::vec::Vec<interaction::Participant>>>,
    interaction: Option<Arc<interaction::State>>,
}

impl View {
    pub(super) fn active(&self) -> bool {
        self.meeting
            .as_ref()
            .is_some_and(|meeting| meeting.phase.is_active())
    }
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Meeting {
    id: Uuid,
    target: Target,
    phase: Phase,
    is_muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_message: Option<&'static str>,
    #[serde(skip)]
    incoming: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_muted: Option<bool>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    #[serde(rename = "meetingURL", skip_serializing_if = "Option::is_none")]
    meeting_url: Option<String>,
    #[serde(rename = "conversationID", skip_serializing_if = "Option::is_none")]
    conversation_id: Option<String>,
    display_name: String,
    #[serde(skip)]
    recipient: Option<Recipient>,
}

impl Target {
    fn is_conversation(&self) -> bool {
        self.conversation_id.is_some() || self.recipient.is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Connecting,
    Ringing,
    Connected,
    Failed,
    Ended,
}

impl Phase {
    fn is_active(self) -> bool {
        matches!(self, Self::Connecting | Self::Ringing | Self::Connected)
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Media {
    microphone_muted: bool,
    camera_enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Work {
    ticket: Uuid,
    command: Uuid,
    #[serde(flatten)]
    kind: WorkKind,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum WorkKind {
    Join {
        account: String,
        revision: String,
        #[serde(rename = "selfID")]
        self_id: String,
        credential_generation: String,
        #[serde(rename = "callID")]
        call_id: Uuid,
        url: String,
        media: Media,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation: Option<Box<Target>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        direct: Option<Box<DirectWork>>,
        resolution: Box<JoinResolution>,
    },
    Mute {
        muted: bool,
    },
    Interaction {
        action: interaction::Control,
    },
    Stop,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DirectWork {
    recipient: Recipient,
    ring: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    incoming: Option<bool>,
}

#[derive(Deserialize)]
pub struct Report {
    ticket: Uuid,
    #[serde(flatten)]
    update: Update,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Update {
    Outcome {
        command: Uuid,
        accepted: bool,
    },
    Progress {
        phase: Phase,
        muted: bool,
        admission: Option<String>,
        title: Option<String>,
        remote_muted: Option<bool>,
    },
    AudioReady,
    Participants {
        #[serde(rename = "callID")]
        call_id: Uuid,
        participants: Option<std::vec::Vec<interaction::Participant>>,
    },
    Interaction {
        #[serde(rename = "callID")]
        call_id: Uuid,
        interaction: Option<Box<interaction::State>>,
    },
    Closed {
        failed: bool,
    },
}

pub(super) enum Command {
    Join {
        id: Uuid,
        target: JoinTarget,
        media: Media,
    },
    Stop {
        id: Uuid,
    },
    Mute {
        id: Uuid,
        muted: bool,
    },
    Interaction {
        id: Uuid,
        action: interaction::Control,
    },
}

pub(super) enum JoinTarget {
    Link(String),
    Conversation { id: String, joining: bool },
    Direct { recipient: Recipient, joining: bool },
    Incoming(Box<Acceptance>),
}

impl JoinTarget {
    fn snapshot(&self) -> Target {
        match self {
            Self::Link(url) => Target {
                meeting_url: Some(url.clone()),
                conversation_id: None,
                display_name: "Meeting".into(),
                recipient: None,
            },
            Self::Conversation { id, .. } => Target {
                meeting_url: None,
                conversation_id: Some(id.clone()),
                display_name: "Group call".into(),
                recipient: None,
            },
            Self::Direct { recipient, .. } => Target {
                meeting_url: None,
                conversation_id: None,
                display_name: recipient.display_name.clone(),
                recipient: Some(recipient.clone()),
            },
            Self::Incoming(offer) => Target {
                meeting_url: None,
                conversation_id: None,
                display_name: offer.notice.recipient.display_name.clone(),
                recipient: Some(offer.notice.recipient.clone()),
            },
        }
    }
}

impl Command {
    pub(super) fn parse(request: &Request) -> Result<Self, OperationFailure> {
        let fields = &request.payload;
        if matches!(
            request.operation.as_str(),
            "controlCallInteraction" | "performCallActivity" | "inviteCallParticipant"
        ) {
            return Ok(Self::Interaction {
                id: call_sources::uuid(&fields["callID"])?,
                action: interaction::Control::parse(request)?,
            });
        }
        if request.operation == "joinMeetingCall" {
            let code = call_sources::meeting_code(&fields["url"])?;
            let id = call_sources::uuid(&fields["callID"])?;
            let media = if fields["media"].is_null() {
                Media::default()
            } else {
                Media::deserialize(&fields["media"])
                    .map_err(|_| call_sources::failure("invalidRequest"))?
            };
            return Ok(Self::Join {
                id,
                target: JoinTarget::Link(format!("https://meet.google.com/{code}")),
                media,
            });
        }
        let action = fields["action"].as_str();
        if request.operation == "controlConversationCall" {
            if !matches!(action, Some("start" | "join")) {
                return Err(refusal(Failure::UnsupportedOperation));
            }
            let id = call_sources::uuid(&fields["callID"])?;
            let conversation = fields["conversationID"]
                .as_str()
                .filter(|value| {
                    value.split_once('/').is_some_and(|(kind, raw)| {
                        matches!(kind, "space" | "dm") && valid_reference(raw)
                    })
                })
                .ok_or_else(|| call_sources::failure("invalidRequest"))?;
            return Ok(Self::Join {
                id,
                target: JoinTarget::Conversation {
                    id: conversation.into(),
                    joining: action == Some("join"),
                },
                media: Media::default(),
            });
        }
        if matches!(action, Some("start" | "join")) {
            let id = call_sources::uuid(&fields["callID"])?;
            let invalid = || call_sources::failure("invalidRequest");
            let recipient = &fields["recipient"];
            let conversation = recipient["conversationID"]
                .as_str()
                .filter(|id| id.strip_prefix("dm/").is_some_and(valid_reference))
                .ok_or_else(invalid)?;
            let peer = recipient["memberID"]
                .as_str()
                .filter(|id| valid_reference(id))
                .ok_or_else(invalid)?;
            if !fields["muted"].is_null() {
                return Err(invalid());
            }
            return Ok(Self::Join {
                id,
                target: JoinTarget::Direct {
                    recipient: Recipient {
                        conversation_id: conversation.into(),
                        member_id: peer.into(),
                        display_name: String::new(),
                    },
                    joining: action == Some("join"),
                },
                media: Media::default(),
            });
        }
        if !matches!(action, Some("hangUp" | "mute")) {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let id = call_sources::uuid(&fields["callID"])?;
        if !fields["recipient"].is_null() {
            return Err(call_sources::failure("invalidRequest"));
        }
        if action == Some("mute") {
            let muted = fields["muted"]
                .as_bool()
                .ok_or_else(|| call_sources::failure("invalidRequest"))?;
            Ok(Self::Mute { id, muted })
        } else if fields["muted"].is_null() {
            Ok(Self::Stop { id })
        } else {
            Err(call_sources::failure("invalidRequest"))
        }
    }
}

impl ControlHost {
    /// The embedding runtime establishes this registration outside client frames.
    pub fn register_call_driver(
        &mut self,
        device: Device,
        wake: impl Fn() + Send + 'static,
    ) -> Result<(), Error> {
        if !(1..=128).contains(&device.device.len()) || !(1..=128).contains(&device.principal.len())
        {
            return Err(Error::Invalid);
        }
        let key = device.key();
        if self.calls.ports.contains_key(&key) {
            return Err(Error::Conflict);
        }
        if self.calls.ports.len() >= 64 {
            return Err(Error::Overloaded);
        }
        self.calls.ports.insert(
            key,
            Port {
                wake: Box::new(wake),
                lease: None,
                queued: VecDeque::new(),
            },
        );
        Ok(())
    }

    /// The embedding runtime drains its hardware before closing the port.
    pub fn unregister_call_driver(&mut self, device: &Device) {
        if let Some(port) = self.calls.ports.remove(&device.key()) {
            if let Some(mut lease) = port.lease {
                lease.reject_pending("accountDisabled");
                let mut meeting = lease.meeting();
                meeting.phase = Phase::Ended;
                meeting.admission = None;
                lease.publish(meeting);
            }
        }
    }

    pub fn next_call_work(&mut self, device: &Device) -> Result<Option<Work>, Error> {
        let port = self
            .calls
            .ports
            .get_mut(&device.key())
            .ok_or(Error::NotAuthorized)?;
        Ok(port.queued.pop_front())
    }

    pub fn report_call_work(&mut self, device: &Device, report: Report) -> Result<(), Error> {
        let port = self
            .calls
            .ports
            .get_mut(&device.key())
            .ok_or(Error::NotAuthorized)?;
        let lease = port
            .lease
            .as_mut()
            .filter(|lease| lease.ticket == report.ticket)
            .ok_or(Error::StaleAccount)?;
        match report.update {
            Update::Outcome { command, accepted } => {
                let waiter = lease.pending.remove(&command).ok_or(Error::StaleAccount)?;
                if let Some(signaling) = &mut lease.signaling {
                    signaling.clear_guest(command);
                }
                let result = if accepted {
                    Ok(())
                } else {
                    Err(super::provider_failure())
                };
                let _ = waiter.send(result);
            }
            Update::Progress {
                phase,
                muted,
                title,
                admission,
                remote_muted,
            } => {
                let mut meeting = lease.meeting();
                if lease.stopping
                    || !phase.is_active()
                    || (phase == Phase::Ringing && meeting.target.recipient.is_none())
                {
                    return Err(Error::StaleAccount);
                }
                meeting.phase = phase;
                meeting.is_muted = muted;
                meeting.remote_muted = remote_muted.filter(|_| meeting.target.recipient.is_some());
                meeting.admission = admission.filter(|value| value.len() <= 128);
                if let Some(title) = title.filter(|title| {
                    meeting.target.meeting_url.is_some() && (1..=1024).contains(&title.len())
                }) {
                    meeting.target.display_name = title;
                }
                lease.publish(meeting);
            }
            Update::AudioReady => {
                if lease.stopping {
                    return Err(Error::StaleAccount);
                }
                lease
                    .signaling
                    .as_mut()
                    .ok_or(Error::StaleAccount)?
                    .audio_ready()?;
            }
            Update::Participants {
                call_id,
                participants,
            } => {
                lease.check_metadata(call_id)?;
                if participants
                    .as_ref()
                    .is_some_and(|rows| !interaction::roster_valid(rows))
                {
                    return Err(Error::Invalid);
                }
                let participants = participants.map(Arc::new);
                lease.view.send_if_modified(|view| {
                    if view.participants == participants {
                        return false;
                    }
                    view.participants = participants;
                    view.sequence = view.sequence.saturating_add(1);
                    true
                });
            }
            Update::Interaction {
                call_id,
                interaction,
            } => {
                let signaling = lease.check_metadata(call_id)?;
                if let Some(state) = &interaction {
                    state.validate(&signaling.url)?;
                }
                let interaction = interaction.map(|state| Arc::from(*state));
                lease.view.send_if_modified(|view| {
                    if view.interaction == interaction {
                        return false;
                    }
                    view.interaction = interaction;
                    view.sequence = view.sequence.saturating_add(1);
                    true
                });
            }
            Update::Closed { failed } => {
                port.close(
                    failed,
                    if failed {
                        "providerFailure"
                    } else {
                        "accountDisabled"
                    },
                );
            }
        }
        Ok(())
    }
}

impl Broker {
    pub(super) fn available(&self, context: Session<'_>) -> bool {
        self.ports.contains_key(&key(context))
    }

    pub(super) fn busy(&self, context: Session<'_>) -> bool {
        self.ports
            .get(&key(context))
            .is_some_and(|port| port.lease.is_some())
    }

    pub(super) fn retire(&mut self, provider: &ProviderHandle) {
        for port in self.ports.values_mut() {
            if port
                .lease
                .as_ref()
                .is_some_and(|lease| same_provider(&lease.provider, provider))
            {
                port.cancel("accountDisabled");
            }
        }
    }

    pub(super) fn start(
        &mut self,
        context: Session<'_>,
        record: Record,
        provider: ProviderHandle,
        source: SourceBinding,
        command: Command,
        request: &Request,
    ) -> Result<(CommandWait, Option<JoinPreparation>), OperationFailure> {
        let device = key(context);
        let port = self
            .ports
            .get_mut(&device)
            .ok_or_else(|| refusal(Failure::UnsupportedOperation))?;
        let command_id = Uuid::new_v4();
        let (result, completed) = oneshot::channel();
        let (kind, preparation) = match command {
            Command::Join { id, target, media } => {
                if port.lease.is_some() {
                    return Err(call_sources::failure("deviceBusy"));
                }
                let provider_ticket = provider.ticket;
                let lease = Lease {
                    ticket: Uuid::new_v4(),
                    provider,
                    source: source.id,
                    owner: identity(context.session),
                    view: source.view.clone(),
                    pending: BTreeMap::new(),
                    stopping: false,
                    stop_command: None,
                    signaling: None,
                    invitations: BTreeSet::new(),
                    activities: BTreeSet::new(),
                };
                lease.publish(Meeting {
                    id,
                    target: target.snapshot(),
                    phase: Phase::Connecting,
                    is_muted: media.microphone_muted,
                    admission: None,
                    failure_message: None,
                    incoming: matches!(target, JoinTarget::Incoming(_)),
                    remote_muted: None,
                });
                let preparation = JoinPreparation {
                    pending: CancelJoin {
                        device,
                        ticket: lease.ticket,
                        command: command_id,
                    },
                    provider_ticket,
                    record,
                    id,
                    target,
                    media,
                };
                port.lease = Some(lease);
                (None, Some(preparation))
            }
            Command::Mute { id, muted } => {
                let lease = owned(port, &provider, source.id, context, id)?;
                if lease.stopping
                    || !matches!(lease.meeting().phase, Phase::Connected | Phase::Ringing)
                    || !lease.pending.is_empty()
                {
                    return Err(call_sources::failure("deviceBusy"));
                }
                (Some(WorkKind::Mute { muted }), None)
            }
            Command::Interaction { id, action } => {
                let lease = owned(port, &provider, source.id, context, id)?;
                action.admit(lease, command_id)?;
                (Some(WorkKind::Interaction { action }), None)
            }
            Command::Stop { id } => {
                let lease = owned(port, &provider, source.id, context, id)?;
                if lease.stopping {
                    return Err(call_sources::failure("deviceBusy"));
                }
                lease.begin_stop();
                lease.stop_command = Some(command_id);
                (Some(WorkKind::Stop), None)
            }
        };
        let lease = port
            .lease
            .as_mut()
            .expect("commands require an admitted lease");
        lease.pending.insert(command_id, result);
        if let Some(kind) = kind {
            port.queued.push_back(Work {
                ticket: lease.ticket,
                command: command_id,
                kind,
            });
            (port.wake)();
        }
        let wait = CommandWait {
            header: request.header.clone(),
            deadline: request.deadline,
            completed,
            cancel_join: preparation.as_ref().map(|work| work.pending.clone()),
            view: source.view.subscribe(),
            source: source.id,
        };
        Ok((wait, preparation))
    }
}

pub(super) struct SourceBinding {
    id: Uuid,
    view: watch::Sender<View>,
}

impl From<&Source> for SourceBinding {
    fn from(source: &Source) -> Self {
        Self {
            id: source.id,
            view: source.view.clone(),
        }
    }
}

fn same_provider(a: &ProviderHandle, b: &ProviderHandle) -> bool {
    a.ticket == b.ticket && a.account == b.account
}

fn owned<'a>(
    port: &'a mut Port,
    provider: &ProviderHandle,
    source: Uuid,
    context: Session<'_>,
    id: Uuid,
) -> Result<&'a mut Lease, OperationFailure> {
    port.lease
        .as_mut()
        .filter(|lease| {
            same_provider(&lease.provider, provider)
                && lease.source == source
                && lease.owner == identity(context.session)
                && lease.meeting().id == id
        })
        .ok_or_else(|| refusal(Failure::NotAuthorized))
}

pub struct CommandWait {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    completed: oneshot::Receiver<Result<(), OperationFailure>>,
    view: watch::Receiver<View>,
    source: Uuid,
    cancel_join: Option<CancelJoin>,
}

pub struct JoinRequest {
    pub(super) wait: CommandWait,
    pub(super) prepare: JoinPreparation,
    pub(super) _permit: Arc<()>,
}

impl JoinRequest {
    pub(super) fn account_id(&self) -> &str {
        &self.prepare.record.id
    }

    pub(super) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.prepare.provider_ticket == provider.ticket
            && identity(self.account_id()) == provider.account
    }

    pub(super) fn withhold(
        self,
        host: &core::cell::RefCell<ControlHost>,
    ) -> Result<std::vec::Vec<u8>, EndpointError> {
        self.prepare.finish(
            &mut host.borrow_mut().calls,
            Err(refusal(Failure::Overloaded)),
        );
        encode_reply(self.wait.header, Err(refusal(Failure::Overloaded)))
    }
}

pub(super) struct JoinPreparation {
    pending: CancelJoin,
    provider_ticket: u64,
    record: Record,
    id: Uuid,
    target: JoinTarget,
    media: Media,
}

impl JoinPreparation {
    pub(super) async fn run<C: CookieStore>(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut C,
        shutdown: watch::Receiver<bool>,
    ) {
        let result = match &self.target {
            JoinTarget::Link(url) => match normalized_code(url) {
                Some(code) => MeetingLinks {
                    api,
                    cookies,
                    shutdown,
                }
                .resolve_join(code)
                .await
                .map(|(resolution, config)| (None, resolution, config))
                .map_err(|_| super::provider_failure()),
                None => Err(call_sources::failure("invalidRequest")),
            },
            JoinTarget::Conversation { id, joining } => group_calls::prepare(
                scope,
                api,
                cookies,
                shutdown,
                group_calls::CallPlan {
                    id,
                    joining: *joining,
                    peer: None,
                    offered: None,
                },
            )
            .await
            .map(|(title, resolution, config)| (Some(title), resolution, config)),
            JoinTarget::Direct { recipient, joining } => group_calls::prepare(
                scope,
                api,
                cookies,
                shutdown,
                group_calls::CallPlan {
                    id: &recipient.conversation_id,
                    joining: *joining,
                    peer: Some(&recipient.member_id),
                    offered: None,
                },
            )
            .await
            .map(|(_, resolution, config)| (None, resolution, config)),
            JoinTarget::Incoming(offer) => {
                let mut offer_valid = offer.valid.clone();
                let recipient = &offer.notice.recipient;
                let result = tokio::select! {
                    biased;
                    _ = offer_valid.wait_for(|valid| !*valid) => Err(call_sources::failure("staleCallSource")),
                    result = group_calls::prepare(scope, api, cookies, shutdown, group_calls::CallPlan {
                        id: &recipient.conversation_id, joining: true, peer: Some(&recipient.member_id),
                        offered: Some(&offer.ring.reference),
                    }) => result,
                };
                let still_current = call_sources::incoming::finish(scope, offer.notice.id)
                    .map_err(|_| call_sources::failure("staleCallSource"));
                result.and_then(|(_, resolution, config)| {
                    still_current.map(|()| (None, resolution, config))
                })
            }
        };
        self.finish(&mut scope.host.borrow_mut().calls, result);
    }

    fn finish(
        self,
        broker: &mut Broker,
        result: Result<(Option<String>, JoinResolution, Configuration), OperationFailure>,
    ) {
        let Some(port) = self.pending.port(broker) else {
            return;
        };
        let lease = port.lease.as_mut().expect("checked pending join");
        if lease.stopping {
            return;
        }
        match result {
            Ok((title, resolution, configuration)) => {
                let conversation = title.map(|title| {
                    let mut snapshot = lease.meeting();
                    snapshot.target.display_name = title;
                    let target = snapshot.target.clone();
                    lease.publish(snapshot);
                    Box::new(target)
                });
                let (direct, receiver) = match self.target {
                    JoinTarget::Direct { recipient, joining } => (
                        Some(Box::new(DirectWork {
                            recipient,
                            ring: !joining,
                            incoming: None,
                        })),
                        None,
                    ),
                    JoinTarget::Incoming(offer) => (
                        Some(Box::new(DirectWork {
                            recipient: offer.notice.recipient,
                            ring: false,
                            incoming: Some(true),
                        })),
                        Some(device::Receiver {
                            id: offer.ring.id.clone(),
                            client_id: offer.ring.client.clone(),
                        }),
                    ),
                    _ => (None, None),
                };
                let invite = direct
                    .as_ref()
                    .filter(|direct| direct.ring)
                    .map(|direct| direct.recipient.member_id.clone());
                lease.signaling = Some(signaling::SignalSession::new(
                    configuration,
                    resolution.space_name.clone(),
                    resolution.url.clone(),
                    invite,
                    receiver,
                ));
                port.queued.push_back(Work {
                    ticket: self.pending.ticket,
                    command: self.pending.command,
                    kind: WorkKind::Join {
                        account: self.record.id,
                        revision: self.record.revision,
                        self_id: self.record.self_id,
                        credential_generation: self.record.credential_generation,
                        call_id: self.id,
                        url: resolution.url.clone(),
                        media: self.media,
                        conversation,
                        direct,
                        resolution: Box::new(resolution),
                    },
                });
                (port.wake)();
            }
            Err(failure) => port.close(true, &failure.code),
        }
    }
}

#[derive(Clone)]
struct CancelJoin {
    device: Key,
    ticket: Uuid,
    command: Uuid,
}

impl CancelJoin {
    fn port<'a>(&self, broker: &'a mut Broker) -> Option<&'a mut Port> {
        broker.ports.get_mut(&self.device).filter(|port| {
            port.lease.as_ref().is_some_and(|lease| {
                lease.ticket == self.ticket && lease.pending.contains_key(&self.command)
            })
        })
    }

    fn cancel(self, broker: &mut Broker) {
        if let Some(port) = self.port(broker) {
            port.cancel("accountDisabled");
        }
    }
}

impl CommandWait {
    pub(super) async fn finish(
        self,
        host: &core::cell::RefCell<ControlHost>,
        abandoned: impl core::future::Future<Output = ()>,
    ) -> Option<Result<std::vec::Vec<u8>, EndpointError>> {
        let result = tokio::select! {
            biased;
            result = self.completed => Some(result.unwrap_or_else(|_| Err(call_sources::failure("accountDisabled")))),
            _ = abandoned => None,
            _ = until_deadline(self.deadline, now()) => Some(Err(refusal(Failure::DeadlineExceeded))),
        };
        if let Some(cancel) = self.cancel_join {
            cancel.cancel(&mut host.borrow_mut().calls);
        }
        Some(encode_reply(
            self.header,
            result?.map(|()| state(self.source, &self.view.borrow(), true)),
        ))
    }
}

pub(super) fn state(source: Uuid, view: &View, available: bool) -> Value {
    let mut value = json!({"version":format!("{source}:{}", view.sequence),"isListening":false,"recipients":[],
        "supportsMeetingLinkCreation":true,"supportsMeetingLinkPreview":true});
    if available {
        value["isListening"] = json!(view.listening);
        if view.listener_starting {
            value["isListenerStarting"] = json!(true);
        }
        value["recipients"] = json!(view.recipients.as_ref());
        value["supportsExistingJoin"] = json!(true);
        value["supportsMeetingLinks"] = json!(true);
        value["supportsMeetingJoinMedia"] = json!(true);
        value["supportsConversationCalls"] = json!(true);
        value["meetingLinkHosts"] = json!(["meet.google.com"]);
    }
    if let Some(incoming) = view
        .incoming
        .as_ref()
        .filter(|_| available && !view.active())
    {
        value["call"] = json!({"id": incoming.id, "recipient": incoming.recipient,
            "direction": "incoming", "phase": "incoming", "isMuted": false});
        return value;
    }
    if let Some(meeting) = &view.meeting {
        if let Some(participants) = &view.participants {
            value["participants"] = json!(participants.as_ref());
        }
        if let Some(interaction) = &view.interaction {
            value["interaction"] = json!(interaction.as_ref());
        }
        if let Some(recipient) = &meeting.target.recipient {
            let mut call = json!(meeting);
            call.as_object_mut()
                .expect("meeting is a JSON object")
                .remove("target");
            call["recipient"] = json!(recipient);
            call["direction"] = json!(if meeting.incoming {
                "incoming"
            } else {
                "outgoing"
            });
            value["call"] = call;
        } else {
            value[if meeting.target.conversation_id.is_some() {
                "conversationCall"
            } else {
                "meetingCall"
            }] = json!(meeting);
        }
    }
    value
}
