use super::{
    GoogleLiveSession, ProviderDelivery,
    activity::thread_fact,
    history::{identifier, require_conversation},
    proto,
    recovery::build_header,
    writes::topic_id,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session, encode_reply,
            provider::commands::until_deadline, provider_failure, refusal, runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{format, string::String, sync::Arc, vec::Vec};
use tokio::sync::{Mutex, watch};

/// The existing follow request is a desired-state write with a unit reply.
/// Its account owns the single sent attempt while the provider confirms it.
pub struct ThreadFollowRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    conversation: String,
    thread: String,
    followed: bool,
    lane: Arc<Mutex<()>>,
    _permit: Arc<()>,
}

impl ThreadFollowRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, now)?;
        let conversation = identifier(&request.payload["conversationID"])?;
        let thread = identifier(&request.payload["threadID"])?;
        let followed = request.payload["followed"]
            .as_bool()
            .ok_or_else(invalid_request)?;
        if topic_id(conversation, thread).is_none() {
            return Err(invalid_request());
        }
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        require_conversation(binding, conversation)?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel))
            .ok_or_else(overloaded)?;
        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let lane = runtime.mutation_lanes.lane(conversation, Some(thread));
        Ok(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            conversation: conversation.into(),
            thread: thread.into(),
            followed,
            lane,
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
        let request_shutdown = shutdown.clone();
        let result = match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => Err(overloaded()),
                _ = connection.wait_for(|current| current.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                result = self.change(scope, api, cookies, request_shutdown, caller_present) => result,
            },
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
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel));
        if channel != Some(self.channel) {
            return Err(overloaded());
        }
        require_conversation(binding, &self.conversation)?;
        Ok(binding)
    }

    async fn change(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let _lane = tokio::select! {
            biased;
            _ = until_deadline(self.deadline, now()) => return Err(refusal(Failure::DeadlineExceeded)),
            guard = self.lane.lock() => guard,
        };
        if !caller_present() {
            return Err(overloaded());
        }
        {
            let mut host = scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?;
        }
        let topic = topic_id(&self.conversation, &self.thread).ok_or_else(invalid_request)?;
        let body = proto::build(
            "MarkTopicMuteStateRequest",
            [
                (1, Wire::Message(topic)),
                (2, Wire::Bool(!self.followed)),
                (100, Wire::Message(build_header())),
            ],
        )
        .encode_to_vec();
        if self.deadline.is_some_and(|deadline| deadline <= now()) {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        let response = api
            .call(
                RpcRequest {
                    method: "mark_Topic_mute_state",
                    body,
                    xsrf_token: scope.xsrf_token,
                    maximum_response_bytes: 64 * 1024,
                },
                cookies,
                shutdown,
            )
            .await
            .map_err(|_| transport_failure())?;
        match response.status {
            200 => {}
            401 => return Err(provider_error(json!({"type":"notAuthenticated"}))),
            _ => return Err(transport_failure()),
        }
        let confirmed = response.candidates().any(|(_, candidate)| {
            proto::decode("MarkTopicMuteStateResponse", candidate.as_ref())
                .is_ok_and(|reply| reply.unknown_fields().any(|field| field.number() == 1))
        });
        if !confirmed {
            return Err(provider_error(json!({
                "type":"unknown","message":"The provider did not confirm the thread follow change."
            })));
        }

        let mut host = scope.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?;
        let event = thread_fact(
            &self.conversation,
            &self.thread,
            json!({"type":"followed","followed":self.followed}),
        );
        let event = serde_json::to_vec(&event).map_err(|_| provider_failure())?;
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-thread-follow:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &[&event],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now(),
        )
        .map_err(|_| provider_failure())?;
        Ok(json!({}))
    }
}

fn invalid_request() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

fn transport_failure() -> OperationFailure {
    provider_error(
        json!({"type":"transport","message":"Could not change following for the thread."}),
    )
}

fn provider_error(details: Value) -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(details),
    }
}
