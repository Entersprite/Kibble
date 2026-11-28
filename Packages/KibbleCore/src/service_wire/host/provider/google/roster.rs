use super::{
    GoogleLiveSession, ProviderDelivery, conversation_id, message_read::group, profiles, proto,
    recovery::build_header, writes::group_id,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session,
            clients::Lease,
            encode_reply,
            projection::has_conversation,
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::Arc,
    time::Instant,
    vec,
    vec::Vec,
};
use tokio::{sync::watch, time};

const MAXIMUM_PAGES: usize = 10;
const MAXIMUM_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// A transient lookup owned by one exact client attachment and channel SID.
pub struct RosterRequest {
    header: Header,
    provider: ProviderHandle,
    lease: Arc<Lease>,
    channel: Ticket,
    deadline: DateTime<Utc>,
    conversation: String,
    _permit: Arc<()>,
}

impl RosterRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Option<Self>, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, now)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let lease = binding.roster_lease(request, context, now)?;
        let conversation = request.payload["command"]["conversationID"]
            .as_str()
            .filter(|id| id.len() <= 1024)
            .ok_or_else(invalid_request)?;
        let (kind, _, _) = group(conversation).ok_or_else(invalid_request)?;
        require_conversation(binding, conversation)?;
        if kind == 3 {
            // The existing world projection carries the DM's membership.
            return Ok(None);
        }

        let channel = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel))
            .ok_or_else(overloaded)?;
        let deadline = request.deadline.ok_or_else(invalid_request)?;
        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        runtime
            .rosters
            .retain(|_, permit| permit.strong_count() != 0);
        let key = identity(conversation);
        if runtime.rosters.contains_key(&key) {
            return Err(overloaded());
        }
        runtime.rosters.insert(key, Arc::downgrade(&permit));
        Ok(Some(Self {
            header: request.header.clone(),
            provider,
            lease,
            channel,
            deadline,
            conversation: conversation.into(),
            _permit: permit,
        }))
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
        let request_shutdown = shutdown.clone();
        let admission = self.check(scope).map(|connection| {
            (
                connection,
                (self.deadline - now()).to_std().unwrap_or_default(),
            )
        });
        let result = match admission {
            Err(error) => Err(error),
            Ok((mut connection, remaining)) => tokio::select! {
                biased;
                _ = self.lease.wait_inactive() => Err(expired_lease()),
                _ = shutdown.wait_for(|stopped| *stopped) => Err(overloaded()),
                _ = connection.wait_for(|current| current.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = time::sleep(remaining) => Err(refusal(Failure::DeadlineExceeded)),
                result = self.load(scope, api, cookies, request_shutdown) => result,
            },
        };
        encode_reply(self.header, result)
    }

    fn validate<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        if self.deadline <= now() {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        if !self.lease.active(Instant::now()) {
            return Err(expired_lease());
        }
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let current = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel));
        if current != Some(self.channel) {
            return Err(overloaded());
        }
        require_conversation(binding, &self.conversation)?;
        Ok(binding)
    }

    fn check(
        &self,
        scope: &GoogleLiveSession<'_>,
    ) -> Result<watch::Receiver<Option<super::device_activity::ActivityLink>>, OperationFailure>
    {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let binding = self.validate(&mut host)?;
        binding
            .runtime
            .as_ref()
            .map(|runtime| runtime.channel_changes())
            .ok_or_else(overloaded)
    }

    async fn load(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Value, OperationFailure> {
        let group = group_id(&self.conversation).ok_or_else(invalid_request)?;
        let mut token = None;
        let mut tokens = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut ids = Vec::new();
        for _ in 0..MAXIMUM_PAGES {
            self.check(scope)?;
            let response = api
                .call(
                    RpcRequest {
                        method: "list_members",
                        body: list_request(&group, token.as_deref()),
                        xsrf_token: scope.xsrf_token,
                        maximum_response_bytes: MAXIMUM_PAGE_BYTES,
                    },
                    cookies,
                    shutdown.clone(),
                )
                .await
                .map_err(|_| roster_error("transport", "Could not load the space roster."))?;
            self.check(scope)?;
            if response.status != 200 {
                return Err(roster_error(
                    "transport",
                    "Could not load the space roster.",
                ));
            }
            let decoded = response.candidates().find_map(|(_, body)| {
                proto::fields(proto::decode("ListMembersResponse", body.as_ref()).ok()?).ok()
            });
            let page = decoded
                .as_ref()
                .and_then(|decoded| parse_page(Fields::new(decoded), &self.conversation))
                .ok_or_else(|| roster_error("decoding", "The space roster could not be read."))?;
            ids.extend(
                page.members
                    .into_iter()
                    .filter(|member| seen.insert(identity(member))),
            );
            token = page.continuation;
            if let Some(token) = &token {
                if !tokens.insert(token.clone()) {
                    return Err(roster_error(
                        "decoding",
                        "The space roster repeated its page token.",
                    ));
                }
            } else {
                break;
            }
        }

        let mut profiles = BTreeMap::new();
        for batch in ids.chunks(profiles::BATCH) {
            self.check(scope)?;
            let page =
                profiles::read_profiles(api, cookies, shutdown.clone(), scope.xsrf_token, batch)
                    .await
                    .map_err(|error| OperationFailure {
                        code: "providerFailure".into(),
                        details: Some(error.event()),
                    })?;
            profiles.extend(page.members.into_iter().filter_map(|member| {
                let id = identity(member["id"].as_str()?);
                Some((id, member))
            }));
        }
        let roster: Vec<_> = ids
            .iter()
            .filter_map(|id| profiles.remove(&identity(id)))
            .collect();
        self.publish(scope, roster, token.is_some())?;
        Ok(json!({}))
    }

    fn publish(
        &self,
        scope: &GoogleLiveSession<'_>,
        members: Vec<Value>,
        truncated: bool,
    ) -> Result<(), OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        self.validate(&mut host)?;
        let mut events = Vec::new();
        let humans: Vec<_> = members
            .iter()
            .filter(|member| member["kind"] == "human")
            .filter_map(|member| member["id"].as_str().map(identity))
            .collect();
        if !members.is_empty() {
            events.push(json!({"type":"membersChanged","conversationID":self.conversation,"members":members}));
        }
        if truncated {
            let message =
                format!("The space roster contains only the first {MAXIMUM_PAGES} pages.");
            events
                .push(json!({"type":"backendError","error":{"type":"unknown","message":message}}));
        }
        if events.is_empty() {
            return Ok(());
        }
        let frames = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| provider_failure())?;
        let events: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-roster:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &events,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now(),
        )
        .map_err(|_| provider_failure())?;
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        binding.clients.remember_presence(humans.into_iter());
        Ok(())
    }
}

pub(super) struct Page {
    members: Vec<String>,
    pub owners: Vec<String>,
    pub continuation: Option<String>,
}

pub(super) fn parse_page(response: Fields<'_, '_>, conversation: &str) -> Option<Page> {
    let provider_space = conversation.strip_prefix("space/")?;
    let mut members = Vec::new();
    let mut owners = Vec::new();
    for membership in response.repeated(1) {
        let Some(id) = membership.nested(1) else {
            continue;
        };
        if let Some(space) = id.nested(2) {
            if !space
                .text(1)
                .is_some_and(|space| equivalent(space, provider_space))
            {
                return None;
            }
        }
        if let Some(group) = id.nested(3) {
            if !conversation_id(&group).is_some_and(|group| equivalent(&group, conversation)) {
                return None;
            }
        }
        if membership.integer(3) == Some(2) {
            if let Some(user) = id
                .nested(1)
                .and_then(|member| member.nested(1))
                .and_then(|user| user.text(1))
                .filter(|id| !id.is_empty())
            {
                members.push(user.into());
                if membership.integer(5) == Some(4)
                    && (id.nested(2).is_some() || id.nested(3).is_some())
                {
                    owners.push(user.into());
                }
            }
        }
    }
    let continuation = response.text(3).filter(|token| !token.is_empty());
    if continuation.is_some_and(|token| token.len() > 4096) {
        return None;
    }
    Some(Page {
        members,
        owners,
        continuation: continuation.map(String::from),
    })
}

pub(super) fn list_request(group: &DynamicMessage, token: Option<&str>) -> Vec<u8> {
    list_request_for(group, token, 1)
}

pub(super) fn list_request_for(
    group: &DynamicMessage,
    token: Option<&str>,
    filter: i32,
) -> Vec<u8> {
    let mut fields = vec![
        (2, Wire::List(vec![Wire::I32(4), Wire::I32(5)])),
        (5, Wire::Message(group.clone())),
        (7, Wire::I32(filter)),
        (100, Wire::Message(build_header())),
    ];
    if let Some(token) = token {
        fields.push((4, Wire::String(token.into())));
    }
    proto::build("ListMembersRequest", fields).encode_to_vec()
}

fn require_conversation(binding: &mut Binding, conversation: &str) -> Result<(), OperationFailure> {
    if binding
        .database
        .read(|storage| has_conversation(storage, conversation))
        .map_err(|_| provider_failure())?
    {
        Ok(())
    } else {
        Err(invalid_request())
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

fn expired_lease() -> OperationFailure {
    OperationFailure {
        code: "clientAttachmentExpired".into(),
        details: None,
    }
}

fn invalid_request() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}

fn roster_error(kind: &str, message: &str) -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(json!({"type":kind,"message":message})),
    }
}
