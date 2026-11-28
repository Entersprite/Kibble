use super::{
    Binding, EndpointError, OperationFailure, Request, Session, live::LiveEvents,
    projection::has_conversation, provider_failure, records::identity, refusal,
};
use crate::{
    client_interests::{self, Attach, Hint, PreviousHint, Slot},
    service::Failure,
    subscriptions::Attachment,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

mod typing;
use typing::Claims;
pub(super) use typing::Target as TypingTarget;
#[cfg(feature = "service-runtime")]
pub(super) use typing::{Acknowledgement, TypingWatch};

const LEASE: Duration = Duration::from_secs(client_interests::LEASE_SECONDS as u64);
const FENCE: Duration = Duration::from_secs(client_interests::FENCE_SECONDS as u64);

#[derive(Default)]
pub(super) struct Clients {
    sessions: BTreeMap<Key, Client>,
    typing_revision: u64,
    #[cfg(feature = "service-runtime")]
    typing: Option<typing::Signals>,
    #[cfg(feature = "service-runtime")]
    activity: Option<tokio::sync::watch::Sender<crate::channel_http::ActivityInterests>>,
    #[cfg(feature = "service-runtime")]
    device_reported: bool,
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct Key {
    device: String,
    session: String,
}

impl From<Session<'_>> for Key {
    fn from(context: Session<'_>) -> Self {
        Self {
            device: identity(context.device),
            session: identity(context.session),
        }
    }
}

struct Client {
    generation: u64,
    retained_until: Instant,
    lease: Option<Arc<Lease>>,
    interests: Interests,
}

#[derive(Default)]
struct Interests {
    conversation: Option<String>,
    active: bool,
    presence: std::vec::Vec<String>,
    conversation_stamp: Option<Stamp>,
    active_stamp: Option<Stamp>,
    presence_stamp: Option<Stamp>,
    typing: Claims,
}

struct Stamp {
    sequence: u64,
    expires: Instant,
}

enum Intent {
    Conversation(Option<String>),
    Active(bool),
    Presence(std::vec::Vec<String>),
    Typing(TypingTarget, bool),
}

impl Intent {
    fn decode(command: &Value) -> Result<Self, OperationFailure> {
        match text(command, "type")? {
            "watchConversationActivity" => match command.get("conversationID") {
                Some(Value::String(id)) => Ok(Self::Conversation(Some(id.clone()))),
                None | Some(Value::Null) => Ok(Self::Conversation(None)),
                _ => Err(failure("invalidRequest")),
            },
            "reportActivity" => command
                .get("active")
                .and_then(Value::as_bool)
                .map(Self::Active)
                .ok_or_else(|| failure("invalidRequest")),
            "watchPresence" => command
                .get("members")
                .and_then(Value::as_array)
                .and_then(|members| {
                    members
                        .iter()
                        .map(|member| member.as_str().map(String::from))
                        .collect::<Option<_>>()
                })
                .map(Self::Presence)
                .ok_or_else(|| failure("invalidRequest")),
            "setTyping" => TypingTarget::decode(command),
            "loadMembers" => Err(refusal(Failure::UnsupportedOperation)),
            _ => Err(failure("invalidRequest")),
        }
    }
}

impl Interests {
    fn previous(&self, intent: &Intent, now: Instant) -> Option<PreviousHint> {
        let (stamp, same_command) = match intent {
            Intent::Conversation(conversation) => (
                self.conversation_stamp.as_ref(),
                self.conversation == *conversation,
            ),
            Intent::Active(active) => (self.active_stamp.as_ref(), self.active == *active),
            Intent::Presence(members) => (self.presence_stamp.as_ref(), self.presence == *members),
            Intent::Typing(target, active) => return self.typing.previous(target, *active),
        };
        let stamp = stamp.filter(|stamp| stamp.expires > now)?;
        Some(PreviousHint {
            sequence: stamp.sequence,
            same_command,
        })
    }

    fn apply(&mut self, intent: Intent, sequence: u64, now: Instant) {
        let stamp = Some(Stamp {
            sequence,
            expires: now + FENCE,
        });
        match intent {
            Intent::Conversation(conversation) => {
                self.conversation = conversation;
                self.conversation_stamp = stamp;
            }
            Intent::Active(active) => {
                self.active = active;
                self.active_stamp = stamp;
            }
            Intent::Presence(members) => {
                self.presence = members;
                self.presence_stamp = stamp;
            }
            Intent::Typing(_, _) => unreachable!("typing uses its own lease"),
        }
    }

    fn recent_scopes(&self, now: Instant) -> usize {
        self.typing.len()
            + [
                &self.conversation_stamp,
                &self.active_stamp,
                &self.presence_stamp,
            ]
            .into_iter()
            .filter(|stamp| stamp.as_ref().is_some_and(|stamp| stamp.expires > now))
            .count()
    }
}

pub(super) struct Lease {
    id: Uuid,
    token: String,
    // None means retired. A stream can observe expiry without asking the
    // executor to read SQLite, including while its provider waits on I/O.
    expires: Mutex<Option<Instant>>,
    #[cfg(feature = "service-runtime")]
    changes: tokio::sync::watch::Sender<()>,
}

impl Lease {
    fn new(expires: Instant) -> Self {
        let id = Uuid::new_v4();
        Self {
            id,
            token: id.to_string(),
            expires: Mutex::new(Some(expires)),
            #[cfg(feature = "service-runtime")]
            changes: tokio::sync::watch::channel(()).0,
        }
    }

    pub(super) fn active(&self, now: Instant) -> bool {
        self.expires
            .lock()
            .is_ok_and(|expiry| expiry.is_some_and(|until| until > now))
    }

    fn set_expiry(&self, expiry: Option<Instant>) {
        *self
            .expires
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = expiry;
        #[cfg(feature = "service-runtime")]
        self.changes.send_replace(());
    }

    #[cfg(feature = "service-runtime")]
    pub(super) async fn wait_inactive(&self) {
        let mut changes = self.changes.subscribe();
        loop {
            let expiry = self.expires.lock().ok().and_then(|expiry| *expiry);
            let Some(expiry) = expiry.filter(|expiry| *expiry > Instant::now()) else {
                return;
            };
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(expiry)) => {},
                result = changes.changed() => if result.is_err() { return; },
            }
        }
    }

    pub(super) fn subscription_id(&self) -> Attachment {
        let (first, second) = self.id.as_u64_pair();
        Attachment { first, second }
    }

    fn retire(&self, live: &mut LiveEvents) {
        self.set_expiry(None);
        live.close_attachment(self.subscription_id());
    }
}

impl Binding {
    pub(super) fn client_operation(
        &mut self,
        request: &Request,
        context: Session<'_>,
        utc: DateTime<Utc>,
        authorize_typing: impl FnOnce(
            &mut crate::storage::Database,
            &str,
        ) -> Result<(), OperationFailure>,
    ) -> Result<Value, OperationFailure> {
        let now = Instant::now();
        let key = Key::from(context);
        self.clients.expire(&mut self.live, now);
        match request.operation.as_str() {
            "attachAccountClient" => {
                let generation = stamp(request, "generation", utc)?;
                let expires = utc
                    .checked_add_signed(chrono::TimeDelta::seconds(i64::from(
                        client_interests::LEASE_SECONDS,
                    )))
                    .and_then(|expires| super::super::encode_deadline(expires).ok())
                    .ok_or_else(|| failure("internalFailure"))?;
                let lease = self.clients.attach(key, generation, &mut self.live, now)?;
                Ok(json!({"id":lease.token,"expiresAt":expires}))
            }
            "detachAccountClient" => {
                let token = text(&request.payload, "attachmentID")?;
                if let Some(client) = self.clients.sessions.get_mut(&key) {
                    if client
                        .lease
                        .as_ref()
                        .is_some_and(|lease| lease.token == token)
                    {
                        if let Some(lease) = client.lease.take() {
                            lease.retire(&mut self.live);
                        }
                        client.retained_until = now + FENCE;
                        client.interests = Interests::default();
                        self.clients.publish_activity();
                        self.clients.typing_changed();
                    }
                }
                Ok(json!({}))
            }
            "sendHint" => self.client_hint(request, key, utc, now, authorize_typing),
            _ => Err(refusal(Failure::UnsupportedOperation)),
        }
    }

    fn client_hint(
        &mut self,
        request: &Request,
        key: Key,
        utc: DateTime<Utc>,
        now: Instant,
        authorize_typing: impl FnOnce(
            &mut crate::storage::Database,
            &str,
        ) -> Result<(), OperationFailure>,
    ) -> Result<Value, OperationFailure> {
        let (sequence, _) = self.validated_hint(request, &key, utc, now)?;
        let client = self
            .clients
            .sessions
            .get_mut(&key)
            .ok_or_else(|| failure("clientAttachmentExpired"))?;
        let intent = Intent::decode(&request.payload["command"])?;
        match client_interests::hint(
            sequence,
            client.interests.previous(&intent, now),
            client.interests.recent_scopes(now),
        ) {
            Hint::Ignore => return Ok(json!({})),
            Hint::Conflict => return Err(failure("operationConflict")),
            Hint::Overloaded => return Err(refusal(Failure::Overloaded)),
            Hint::Apply => {}
        }
        if let Intent::Typing(target, active) = intent {
            if active {
                authorize_typing(&mut self.database, &target.conversation)?;
                #[cfg(feature = "service-runtime")]
                if self
                    .runtime
                    .as_ref()
                    .is_none_or(|status| status.channel_changes().borrow().is_none())
                {
                    return Err(refusal(Failure::Overloaded));
                }
                if !client.interests.typing.can_start(&target) {
                    return Err(refusal(Failure::Overloaded));
                }
            }
            let revision = client_interests::next_revision(self.clients.typing_revision)
                .ok_or_else(|| refusal(Failure::Overloaded))?;
            client
                .interests
                .typing
                .apply(target, active, sequence, revision, now);
            self.clients.typing_changed();
            return Ok(json!({}));
        }
        self.apply_hint(intent, key, sequence, now)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn roster_lease(
        &self,
        request: &Request,
        context: Session<'_>,
        utc: DateTime<Utc>,
    ) -> Result<Arc<Lease>, OperationFailure> {
        self.validated_hint(request, &Key::from(context), utc, Instant::now())
            .map(|(_, lease)| lease.clone())
    }

    fn validated_hint(
        &self,
        request: &Request,
        key: &Key,
        utc: DateTime<Utc>,
        now: Instant,
    ) -> Result<(u64, &Arc<Lease>), OperationFailure> {
        if !self.clients.has_activity() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let bytes = serde_json::to_vec(&request.payload).map_err(|_| failure("invalidRequest"))?;
        if bytes.len() > 64 * 1024 {
            return Err(failure("frameTooLarge"));
        }
        let token = request.payload.get("attachmentID").and_then(Value::as_str);
        let lease = self
            .clients
            .sessions
            .get(key)
            .and_then(|client| client.lease.as_ref())
            .filter(|lease| Some(lease.token.as_str()) == token && lease.active(now))
            .ok_or_else(|| failure("clientAttachmentExpired"))?;
        let sequence = stamp(request, "sequence", utc)?;
        Ok((sequence, lease))
    }

    fn apply_hint(
        &mut self,
        intent: Intent,
        key: Key,
        sequence: u64,
        now: Instant,
    ) -> Result<Value, OperationFailure> {
        if let Intent::Conversation(Some(id)) = &intent {
            if id.is_empty()
                || id.len() > 1024
                || !self
                    .database
                    .read(|storage| has_conversation(storage, id))
                    .map_err(|_| provider_failure())?
            {
                return Err(failure("invalidRequest"));
            }
        }
        if let Intent::Presence(members) = &intent {
            if members.len() > 512 {
                return Err(refusal(Failure::Overloaded));
            }
            if members
                .iter()
                .any(|member| member.is_empty() || member.len() > 1024)
            {
                return Err(failure("invalidRequest"));
            }
        }
        #[cfg(feature = "service-runtime")]
        if matches!(intent, Intent::Active(_)) {
            self.clients.device_reported = true;
        }
        let client = self
            .clients
            .sessions
            .get_mut(&key)
            .ok_or_else(|| failure("clientAttachmentExpired"))?;
        client.interests.apply(intent, sequence, now);
        self.clients.publish_activity();
        Ok(json!({}))
    }

    pub(super) fn stream_attachment(
        &mut self,
        token: Option<&str>,
        context: Session<'_>,
    ) -> Result<Option<Arc<Lease>>, EndpointError> {
        let now = Instant::now();
        self.clients.expire(&mut self.live, now);
        token
            .map(|token| {
                self.clients
                    .sessions
                    .get(&Key::from(context))
                    .and_then(|client| client.lease.as_ref())
                    .filter(|lease| lease.token == token)
                    .cloned()
                    .ok_or(EndpointError::AttachmentExpired)
            })
            .transpose()
    }

    pub(super) fn selected_conversation(
        &self,
        context: Session<'_>,
        token: Option<&str>,
    ) -> Option<&str> {
        self.snapshot_client(context, token)?
            .interests
            .conversation
            .as_deref()
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn request_client_replay(&self, context: Session<'_>, token: Option<&str>) {
        if self.snapshot_client(context, token).is_some() {
            if let Some(refill) = self
                .runtime
                .as_ref()
                .and_then(|status| status.history_refill.as_ref())
            {
                refill.replay();
            }
        }
    }

    fn snapshot_client(&self, context: Session<'_>, token: Option<&str>) -> Option<&Client> {
        let client = self.clients.sessions.get(&Key::from(context))?;
        client.lease.as_ref().filter(|lease| {
            lease.active(Instant::now()) && token.is_none_or(|token| lease.token == token)
        })?;
        Some(client)
    }
}

impl Clients {
    fn attach(
        &mut self,
        key: Key,
        generation: u64,
        live: &mut LiveEvents,
        now: Instant,
    ) -> Result<Arc<Lease>, OperationFailure> {
        let current = self.sessions.get(&key).map(|client| Slot {
            generation: client.generation,
            has_lease: client.lease.is_some(),
        });
        let leased = self
            .sessions
            .values()
            .filter(|client| client.lease.is_some())
            .count();
        let plan = client_interests::attach(generation, current, self.sessions.len(), leased);
        match plan {
            Attach::Expired => Err(failure("clientAttachmentExpired")),
            Attach::Overloaded => Err(refusal(Failure::Overloaded)),
            Attach::Renew => {
                let client = self
                    .sessions
                    .get_mut(&key)
                    .ok_or_else(|| failure("internalFailure"))?;
                let lease = client
                    .lease
                    .as_ref()
                    .ok_or_else(|| failure("internalFailure"))?;
                lease.set_expiry(Some(now + LEASE));
                client.retained_until = now + FENCE;
                Ok(lease.clone())
            }
            Attach::Install | Attach::Replace => {
                let lease = Arc::new(Lease::new(now + LEASE));
                let prior = self.sessions.insert(
                    key,
                    Client {
                        generation,
                        retained_until: now + FENCE,
                        lease: Some(lease.clone()),
                        interests: Interests::default(),
                    },
                );
                if let Some(prior) = prior.and_then(|prior| prior.lease) {
                    prior.retire(live);
                    self.publish_activity();
                    self.typing_changed();
                }
                Ok(lease)
            }
        }
    }

    pub(super) fn expire(&mut self, live: &mut LiveEvents, now: Instant) {
        let mut retired = false;
        let mut typing_expired = false;
        self.sessions.retain(|_, client| {
            let expiry = client_interests::expiry(
                client.lease.is_some(),
                client
                    .lease
                    .as_ref()
                    .is_some_and(|lease| !lease.active(now)),
                client.retained_until <= now,
            );
            if expiry.retire_lease {
                if let Some(lease) = client.lease.take() {
                    lease.retire(live);
                    client.interests = Interests::default();
                    retired = true;
                }
            }
            typing_expired |= client.interests.typing.expire(now);
            !expiry.forget_session
        });
        if retired {
            self.publish_activity();
        }
        if retired || typing_expired {
            self.typing_changed();
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn watch_activity(
        &mut self,
    ) -> tokio::sync::watch::Receiver<crate::channel_http::ActivityInterests> {
        let (send, receive) =
            tokio::sync::watch::channel(crate::channel_http::ActivityInterests::default());
        self.activity = Some(send);
        self.publish_activity();
        receive
    }

    fn publish_activity(&self) {
        #[cfg(feature = "service-runtime")]
        if let Some(channel) = &self.activity {
            let leases = self
                .sessions
                .values()
                .filter(|client| client.lease.is_some());
            let groups = leases
                .clone()
                .filter_map(|client| client.interests.conversation.clone())
                .collect();
            let active = self
                .device_reported
                .then(|| leases.clone().any(|client| client.interests.active));
            let presence = leases
                .flat_map(|client| client.interests.presence.iter())
                .map(|id| identity(id))
                .collect();
            channel.send_if_modified(|previous| {
                if previous.groups == groups
                    && previous.active == active
                    && previous.presence == presence
                {
                    return false;
                }
                previous.groups = groups;
                previous.active = active;
                previous.presence = presence;
                true
            });
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn remember_presence(&self, humans: impl Iterator<Item = String>) {
        if let Some(channel) = &self.activity {
            channel.send_if_modified(|previous| {
                let before = previous.discovered_presence.len();
                for id in humans {
                    if previous.discovered_presence.len() >= 16_384 {
                        break;
                    }
                    previous.discovered_presence.insert(id);
                }
                before != previous.discovered_presence.len()
            });
        }
    }

    fn has_activity(&self) -> bool {
        #[cfg(feature = "service-runtime")]
        return self.activity.is_some();
        #[cfg(not(feature = "service-runtime"))]
        false
    }
}

impl Drop for Clients {
    fn drop(&mut self) {
        for lease in self
            .sessions
            .values()
            .filter_map(|client| client.lease.as_ref())
        {
            lease.set_expiry(None);
        }
    }
}

fn stamp(request: &Request, field: &str, utc: DateTime<Utc>) -> Result<u64, OperationFailure> {
    let raw = text(&request.payload, field)?;
    request
        .deadline
        .and_then(|deadline| {
            client_interests::stamp(raw.as_bytes(), (deadline - utc).as_seconds_f64())
        })
        .ok_or_else(|| failure("invalidRequest"))
}

fn text<'a>(payload: &'a Value, key: &str) -> Result<&'a str, OperationFailure> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| failure("invalidRequest"))
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_wire::host::LiveEventPoll;

    #[test]
    fn expiry_retires_buffered_streams_but_keeps_the_generation_fence() {
        let key = || Key {
            device: "d".into(),
            session: "s".into(),
        };
        let now = Instant::now();
        let mut clients = Clients::default();
        let mut live = LiveEvents::default();
        let lease = clients.attach(key(), 1, &mut live, now).unwrap();
        let stream = live.open(std::vec![], Some(lease.clone())).unwrap();
        live.publish(b"buffered");
        lease.set_expiry(Some(now));
        assert!(matches!(
            stream.try_next(),
            LiveEventPoll::AttachmentExpired
        ));
        clients.expire(&mut live, now + LEASE);
        assert_eq!(
            clients
                .attach(key(), 1, &mut live, now + LEASE)
                .err()
                .unwrap()
                .code,
            "clientAttachmentExpired"
        );
        clients.expire(&mut live, now + FENCE);
        assert!(clients.attach(key(), 1, &mut live, now + FENCE).is_ok());
    }

    #[cfg(feature = "service-runtime")]
    #[test]
    fn expiring_one_client_withdraws_only_its_conversation_and_activity() {
        let key = |session: &str| Key {
            device: "device".into(),
            session: session.into(),
        };
        let now = Instant::now();
        let mut clients = Clients::default();
        let mut live = LiveEvents::default();
        let updates = clients.watch_activity();
        let first = clients.attach(key("first"), 1, &mut live, now).unwrap();
        clients.attach(key("second"), 1, &mut live, now).unwrap();
        for (session, id, active) in [("first", "space/one", true), ("second", "dm/two", false)] {
            let client = clients.sessions.get_mut(&key(session)).unwrap();
            client
                .interests
                .apply(Intent::Conversation(Some(id.into())), 1, now);
            client.interests.apply(Intent::Active(active), 1, now);
        }
        clients.device_reported = true;
        clients.publish_activity();
        assert_eq!(updates.borrow().active, Some(true));
        assert_eq!(
            updates.borrow().groups,
            ["dm/two".into(), "space/one".into()].into()
        );

        first.set_expiry(Some(now));
        clients.expire(&mut live, now);
        assert_eq!(updates.borrow().active, Some(false));
        assert_eq!(updates.borrow().groups, ["dm/two".into()].into());
    }
}
