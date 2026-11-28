use super::{
    GoogleLiveSession, GoogleSubmitError, ProviderDelivery, conversation_id, micros, proto,
    recovery::build_header,
    writes::{group_id, topic_id},
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{
            CommandDispatch, CommandOutcome,
            projection::conversation_unread_mark,
            provider::commands::{
                scoped::{MutationPlan, PendingMutation, ScopedMutation},
                until_deadline,
            },
            records::equivalent,
            refusal,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{format, vec::Vec};
use tokio::sync::watch;

impl GoogleLiveSession<'_> {
    pub(super) async fn submit_scoped_mutation(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        mut dispatch: CommandDispatch,
        pending: PendingMutation,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, GoogleSubmitError> {
        let _lane = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return dispatch.refuse(refusal(Failure::Overloaded)).map_err(GoogleSubmitError::Endpoint),
            _ = until_deadline(dispatch.deadline(), clock()) => return dispatch.refuse(refusal(Failure::DeadlineExceeded)).map_err(GoogleSubmitError::Endpoint),
            guard = pending.lane.lock() => guard,
        };
        let (conversation, topic) = pending.mutation.address();
        let address = match topic {
            Some(topic) => topic_id(conversation, topic),
            None => group_id(conversation),
        };
        let Some(address) = address else {
            return dispatch
                .refuse(OperationFailure {
                    code: "invalidRequest".into(),
                    details: None,
                })
                .map_err(GoogleSubmitError::Endpoint);
        };
        let mut requests = ReadRequests {
            scope: self,
            api,
            cookies,
            shutdown,
        };
        if let ScopedMutation::Conversation {
            conversation,
            action,
        } = &pending.mutation
        {
            return requests
                .execute_action(
                    dispatch,
                    &pending.mutation,
                    conversation,
                    *action,
                    address,
                    clock,
                )
                .await;
        }
        let admitted = self.host()?.claim_scoped_dispatch(
            &mut dispatch,
            self.provider,
            &pending.mutation,
            clock(),
        );
        let plan = match admitted {
            Ok(plan) => plan,
            Err(error) => return dispatch.refuse(error).map_err(GoogleSubmitError::Endpoint),
        };
        let result = match pending.mutation {
            ScopedMutation::Group {
                conversation,
                position,
            } => {
                requests
                    .mark_group(
                        &dispatch,
                        &conversation,
                        address,
                        position,
                        plan,
                        &mut clock,
                    )
                    .await
            }
            ScopedMutation::Topic {
                conversation,
                topic,
                position,
            } => requests
                .mark_topic(&conversation, &topic, address, position)
                .await
                .map(Some),
            ScopedMutation::TopicUnread {
                conversation,
                topic,
                mark,
            } => requests
                .mark_unread(&conversation, &topic, address, mark)
                .await
                .map(Some),
            ScopedMutation::Conversation { .. } => unreachable!("dispatched separately"),
        };
        let mut host = self.host()?;
        match result {
            Ok(Some(event)) => host
                .complete_command_event(dispatch, CommandOutcome::Submitted, &event, clock())
                .map(|(reply, _)| reply),
            Ok(None) => host.complete_command(dispatch, CommandOutcome::Submitted),
            Err(error) => host.complete_command(dispatch, error),
        }
        .map_err(GoogleSubmitError::Endpoint)
    }
}

struct ReadRequests<'a, 'host, C> {
    scope: &'a GoogleLiveSession<'host>,
    api: &'a GoogleRpc,
    cookies: &'a mut C,
    shutdown: watch::Receiver<bool>,
}

impl<C: CookieStore> ReadRequests<'_, '_, C> {
    async fn mark_group(
        &mut self,
        dispatch: &CommandDispatch,
        conversation: &str,
        address: DynamicMessage,
        position: i64,
        plan: MutationPlan,
        clock: &mut impl FnMut() -> DateTime<Utc>,
    ) -> Result<Option<Value>, CommandOutcome> {
        if let Some(mark) = plan.unread_mark {
            let reply = self
                .call(WireRequest::GroupUnread, address.clone(), 0)
                .await?;
            require_mark(&reply)?;
            self.project_group_clear(conversation, &mark, clock())?;
            // The first effect has already been admitted. The next RPC still
            // requires the same live account and an unexpired dispatch.
            if !self.scope.host().is_ok_and(|mut host| {
                host.scoped_dispatch_current(dispatch, self.scope.provider, conversation, clock())
            }) {
                return Err(CommandOutcome::Indeterminate);
            }
        }
        let result = self.call(WireRequest::ReadGroup, address, position).await?;
        let result = proto::fields(result).map_err(|_| CommandOutcome::Indeterminate)?;
        let state = Fields::new(&result)
            .nested(1)
            .ok_or(CommandOutcome::Indeterminate)?;
        if let Some(address) = state.nested(1) {
            if let Some(group) = address.nested(2) {
                if !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation)) {
                    return Err(CommandOutcome::Indeterminate);
                }
            }
            if address
                .nested(1)
                .and_then(|member| member.text(1))
                .is_some_and(|member| !member.is_empty() && !equivalent(member, &plan.member))
            {
                return Err(CommandOutcome::AuthenticationLost);
            }
        }
        let position = state
            .integer(2)
            .map(|position| micros(position).ok_or(CommandOutcome::Indeterminate))
            .transpose()?;
        Ok(position.map(|position| {
            json!({
                "type":"readStateChanged", "conversationID":conversation,
                "lastReadAt":position, "unread":state.integer(4).unwrap_or_default()
            })
        }))
    }

    fn project_group_clear(
        &self,
        conversation: &str,
        mark: &str,
        now: DateTime<Utc>,
    ) -> Result<(), CommandOutcome> {
        let mut host = self
            .scope
            .host()
            .map_err(|_| CommandOutcome::Indeterminate)?;
        let (_, binding) = host
            .provider_binding(self.scope.provider)
            .map_err(|_| CommandOutcome::Indeterminate)?;
        let current = binding
            .database
            .read(|storage| conversation_unread_mark(storage, conversation))
            .map_err(|_| CommandOutcome::Indeterminate)?;
        if current.as_deref() != Some(mark) {
            return Ok(());
        }
        let event = serde_json::to_vec(
            &json!({"type":"conversationUnreadMarkChanged","conversationID":conversation}),
        )
        .map_err(|_| CommandOutcome::Indeterminate)?;
        let checkpoint = host
            .provider_checkpoint(self.scope.provider)
            .map_err(|_| CommandOutcome::Indeterminate)?;
        let id = format!("google-unread-clear:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            self.scope.provider,
            &ProviderDelivery {
                id: &id,
                events: &[&event],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now,
        )
        .map_err(|_| CommandOutcome::Indeterminate)?;
        Ok(())
    }

    async fn mark_topic(
        &mut self,
        conversation: &str,
        topic: &str,
        address: DynamicMessage,
        position: i64,
    ) -> Result<Value, CommandOutcome> {
        let reply = self.call(WireRequest::ReadTopic, address, position).await?;
        if !reply.has_field_by_number(2) {
            return Err(CommandOutcome::Indeterminate);
        }
        let position = micros(position).ok_or(CommandOutcome::Indeterminate)?;
        Ok(thread_change(
            conversation,
            topic,
            json!({"type":"read","upTo":position}),
        ))
    }

    async fn mark_unread(
        &mut self,
        conversation: &str,
        topic: &str,
        address: DynamicMessage,
        mark: Option<i64>,
    ) -> Result<Value, CommandOutcome> {
        let reply = self
            .call(WireRequest::UnreadTopic, address, mark.unwrap_or_default())
            .await?;
        require_mark(&reply)?;
        let mut change = json!({"type":"markedUnread"});
        if let Some(mark) = mark {
            change["at"] = json!(micros(mark).ok_or(CommandOutcome::Indeterminate)?);
        }
        Ok(thread_change(conversation, topic, change))
    }

    async fn call(
        &mut self,
        request: WireRequest,
        address: DynamicMessage,
        time: i64,
    ) -> Result<DynamicMessage, CommandOutcome> {
        let (method, message, response) = request.schema();
        let payload = proto::build(
            message,
            [
                (1, Wire::Message(address)),
                (2, Wire::I64(time)),
                (100, Wire::Message(build_header())),
            ],
        )
        .encode_to_vec();
        self.protobuf(method, payload, response, 64 * 1024).await
    }

    async fn protobuf(
        &mut self,
        method: &str,
        payload: Vec<u8>,
        response: &str,
        limit: usize,
    ) -> Result<DynamicMessage, CommandOutcome> {
        let reply = self
            .api
            .call(
                RpcRequest {
                    method,
                    body: payload,
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: limit,
                },
                self.cookies,
                self.shutdown.clone(),
            )
            .await
            .map_err(|_| CommandOutcome::Indeterminate)?;
        match reply.status {
            401 => Err(CommandOutcome::AuthenticationLost),
            200 => reply
                .candidates()
                .find_map(|(_, bytes)| proto::decode(response, &bytes).ok())
                .ok_or(CommandOutcome::Indeterminate),
            _ => Err(CommandOutcome::Indeterminate),
        }
    }
}

enum WireRequest {
    GroupUnread,
    ReadGroup,
    ReadTopic,
    UnreadTopic,
}

impl WireRequest {
    fn schema(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::GroupUnread => (
                "set_mark_as_unread_timestamp",
                "SetMarkAsUnreadTimestampRequest",
                "SetMarkAsUnreadTimestampResponse",
            ),
            Self::ReadGroup => (
                "mark_group_readstate",
                "MarkGroupReadstateRequest",
                "MarkGroupReadstateResponse",
            ),
            Self::ReadTopic => (
                "mark_topic_readstate",
                "MarkTopicReadStateRequest",
                "MarkTopicReadStateResponse",
            ),
            Self::UnreadTopic => (
                "set_topic_unread_timestamp",
                "SetTopicUnreadTimestampRequest",
                "SetTopicUnreadTimestampResponse",
            ),
        }
    }
}

fn require_mark(reply: &DynamicMessage) -> Result<(), CommandOutcome> {
    if reply.has_field_by_number(1) || reply.unknown_fields().any(|field| field.number() == 1) {
        Ok(())
    } else {
        Err(CommandOutcome::Indeterminate)
    }
}

fn thread_change(conversation: &str, topic: &str, change: Value) -> Value {
    json!({"type":"threadChanged","conversationID":conversation,"threadID":topic,"change":change})
}
mod actions;
