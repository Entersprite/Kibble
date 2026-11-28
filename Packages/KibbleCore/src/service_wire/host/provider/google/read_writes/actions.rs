use super::{
    CommandDispatch, CommandOutcome, CookieStore, DynamicMessage, Fields, GoogleSubmitError,
    OperationFailure, ReadRequests, ScopedMutation, Value, Wire, WireRequest, build_header,
    conversation_id, equivalent, json, micros, proto, refusal, require_mark, until_deadline,
};
use crate::{
    channel_http::{BatchRequest, RpcRequest, batch_answer},
    service::Failure,
    service_wire::{
        host::{
            provider::{
                commands::scoped::ConversationAction,
                google::{
                    directory::Directory, message_read::group as provider_group, roster,
                    startup::directory_request,
                },
            },
            provider_failure,
            records::identity,
        },
        parse_deadline,
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::prost::Message;
use std::{collections::BTreeSet, string::String, vec, vec::Vec};

const CLEAR_HISTORY_RPC: &str = "azPJGe";

impl<C: CookieStore> ReadRequests<'_, '_, C> {
    pub(super) async fn execute_action(
        &mut self,
        mut dispatch: CommandDispatch,
        mutation: &ScopedMutation,
        conversation: &str,
        action: ConversationAction,
        group: DynamicMessage,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, GoogleSubmitError> {
        let at = clock();
        if action == ConversationAction::Delete && !self.api.supports_batch() {
            return dispatch
                .refuse(unsupported())
                .map_err(GoogleSubmitError::Endpoint);
        }
        let member = {
            let mut host = self.scope.host()?;
            if !host.scoped_dispatch_current(&dispatch, self.scope.provider, conversation, at) {
                return dispatch
                    .refuse(refusal(Failure::Overloaded))
                    .map_err(GoogleSubmitError::Endpoint);
            }
            host.provider_binding(self.scope.provider)
                .map_err(super::super::GoogleLiveError::from)?
                .0
                .self_id
        };
        let mut stopped = self.shutdown.clone();
        let plan = tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => Err(refusal(Failure::Overloaded)),
            _ = until_deadline(dispatch.deadline(), at) => Err(refusal(Failure::DeadlineExceeded)),
            plan = self.action_plan(conversation, &member, action, &group, at) => plan,
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => return dispatch.refuse(error).map_err(GoogleSubmitError::Endpoint),
        };
        let admission = self.scope.host()?.claim_scoped_dispatch(
            &mut dispatch,
            self.scope.provider,
            mutation,
            clock(),
        );
        if let Err(error) = admission {
            return dispatch.refuse(error).map_err(GoogleSubmitError::Endpoint);
        }
        let effect = self.write_action(plan, conversation, &member, group).await;
        let mut host = self.scope.host()?;
        match effect {
            Ok(effect) => host
                .complete_command_events(
                    dispatch,
                    CommandOutcome::Submitted,
                    &effect.events,
                    clock(),
                    |storage| {
                        if let Some(through) = effect.hidden_through {
                            storage.extend_removal_watermark(
                                conversation.as_bytes(),
                                through as f64 / 1_000_000.0,
                            )?;
                        }
                        Ok(())
                    },
                )
                .map(|(reply, _)| reply),
            Err(outcome) => host.complete_command(dispatch, outcome),
        }
        .map_err(GoogleSubmitError::Endpoint)
    }

    async fn action_plan(
        &mut self,
        conversation: &str,
        member: &str,
        action: ConversationAction,
        group: &DynamicMessage,
        at: DateTime<Utc>,
    ) -> Result<Plan, OperationFailure> {
        let response = self
            .api
            .call(
                RpcRequest {
                    method: "paginated_world",
                    body: directory_request(),
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: 16 * 1024 * 1024,
                },
                self.cookies,
                self.shutdown.clone(),
            )
            .await
            .map_err(|_| provider_failure())?;
        if response.status != 200 {
            return Err(self.preflight_failure(if response.status == 401 {
                CommandOutcome::AuthenticationLost
            } else {
                CommandOutcome::Indeterminate
            }));
        }
        let directory = response
            .candidates()
            .find_map(|(_, body)| Directory::decode(body.as_ref(), at))
            .ok_or_else(provider_failure)?;
        let key = identity(conversation);
        let row = directory
            .action_rows()
            .find_map(|(id, row)| (id == key).then_some(row))
            .ok_or_else(unsupported)?;
        let single = matches!(
            row["kind"].as_str(),
            Some("directMessage" | "appDirectMessage")
        );
        let space = row["kind"] == "space";
        if !single && !space && row["kind"] != "groupDirectMessage" {
            return Err(unsupported());
        }
        let times = ["latestMainMessageAt", "lastActivity"]
            .into_iter()
            .filter_map(|field| {
                row[field]
                    .as_str()
                    .and_then(|date| parse_deadline(date).ok())
                    .map(|date| date.timestamp_micros())
                    .filter(|time| *time > 0)
            });
        Ok(match action {
            ConversationAction::MarkUnread => Plan::MarkUnread(
                times
                    .min()
                    .filter(|time| *time > 1)
                    .ok_or_else(provider_failure)?
                    - 1,
            ),
            ConversationAction::Hide => Plan::Hide(times.max()),
            ConversationAction::Block if single => {
                let peer = direct_peer(row, member).ok_or_else(unsupported)?;
                let mut affected: BTreeSet<String> = directory
                    .action_rows()
                    .filter(|(_, row)| {
                        direct_peer(row, member).is_some_and(|id| equivalent(id, peer))
                    })
                    .filter_map(|(_, row)| row["id"].as_str().map(String::from))
                    .collect();
                affected.insert(conversation.into());
                Plan::Block {
                    peer: Some(peer.into()),
                    affected,
                }
            }
            ConversationAction::Block => Plan::Block {
                peer: None,
                affected: [conversation.into()].into(),
            },
            ConversationAction::Leave if single => return Err(unsupported()),
            ConversationAction::Leave => {
                if space && !self.may_leave(conversation, member, group).await? {
                    return Err(unsupported());
                }
                Plan::Leave
            }
            ConversationAction::Delete if single => {
                let cutoff = times.max().ok_or_else(provider_failure)?;
                let (field, _, raw) = provider_group(conversation).ok_or_else(unsupported)?;
                let kind = if field == 3 { 5 } else { 2 };
                let at = micros(cutoff).ok_or_else(provider_failure)?;
                Plan::ClearHistory {
                    payload: json!([[conversation, raw, kind], cutoff]),
                    at,
                }
            }
            ConversationAction::Delete => return Err(unsupported()),
        })
    }

    async fn may_leave(
        &mut self,
        conversation: &str,
        member: &str,
        group: &DynamicMessage,
    ) -> Result<bool, OperationFailure> {
        self.scope
            .authorize()
            .map_err(|_| refusal(Failure::Overloaded))?;
        let id = proto::build(
            "MembershipId",
            [
                (1, Wire::Message(member_id(member))),
                (3, Wire::Message(group.clone())),
            ],
        );
        let request = with_header(
            "GetMembershipRequest",
            [(2, Wire::List(vec![Wire::Message(id)]))],
        );
        let response = self
            .protobuf(
                "get_membership",
                request,
                "GetMembershipResponse",
                4 * 1024 * 1024,
            )
            .await
            .map_err(|outcome| self.preflight_failure(outcome))?;
        let typed = proto::fields(response).map_err(|_| provider_failure())?;
        let rows = Fields::new(&typed).repeated(2);
        let [own] = rows.as_slice() else {
            return Ok(false);
        };
        let Some(id) = own.nested(1) else {
            return Ok(false);
        };
        if !own_membership(&id, conversation, member) || own.integer(3) != Some(2) {
            return Ok(false);
        }
        match own.integer(5) {
            Some(3 | 6) => Ok(true),
            Some(4) => self.other_owner(conversation, member, group).await,
            _ => Ok(false),
        }
    }

    async fn other_owner(
        &mut self,
        conversation: &str,
        member: &str,
        group: &DynamicMessage,
    ) -> Result<bool, OperationFailure> {
        let mut cursor = None;
        let mut visited = BTreeSet::new();
        for _ in 0..10 {
            self.scope
                .authorize()
                .map_err(|_| refusal(Failure::Overloaded))?;
            let request = roster::list_request(group, cursor.as_deref());
            let reply = self
                .protobuf(
                    "list_members",
                    request,
                    "ListMembersResponse",
                    4 * 1024 * 1024,
                )
                .await
                .map_err(|outcome| self.preflight_failure(outcome))?;
            let parsed = proto::fields(reply).map_err(|_| provider_failure())?;
            let page = roster::parse_page(Fields::new(&parsed), conversation)
                .ok_or_else(provider_failure)?;
            if page.owners.iter().any(|owner| !equivalent(owner, member)) {
                return Ok(true);
            }
            match page.continuation {
                Some(next) if visited.insert(next.clone()) => cursor = Some(next),
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    fn preflight_failure(&self, outcome: CommandOutcome) -> OperationFailure {
        if matches!(outcome, CommandOutcome::AuthenticationLost) {
            if let Ok(mut host) = self.scope.host() {
                host.lose_provider_authentication(self.scope.provider);
            }
            return refusal(Failure::AuthenticationRequired);
        }
        provider_failure()
    }

    async fn write_action(
        &mut self,
        plan: Plan,
        conversation: &str,
        member: &str,
        group: DynamicMessage,
    ) -> Result<ActionEffect, CommandOutcome> {
        let mut hidden_through = None;
        let events = match plan {
            Plan::MarkUnread(mark) => {
                let response = self.call(WireRequest::GroupUnread, group, mark).await?;
                require_mark(&response)?;
                vec![
                    json!({"type":"conversationUnreadMarkChanged", "conversationID":conversation,
                    "at":micros(mark).ok_or(CommandOutcome::Indeterminate)?}),
                ]
            }
            Plan::Hide(through) => {
                let request = with_header(
                    "HideGroupRequest",
                    [(1, Wire::Message(group)), (2, Wire::Bool(true))],
                );
                let response = self
                    .protobuf("hide_group", request, "HideGroupResponse", 256 * 1024)
                    .await?;
                let state = status_reply(response, 3, conversation, member)?;
                if state.hidden == Some(0) {
                    return Err(CommandOutcome::Indeterminate);
                }
                hidden_through = through.max(state.hidden.filter(|time| *time > 0));
                vec![removed(conversation)]
            }
            Plan::Block { peer, affected } => {
                let addressed = match peer {
                    Some(peer) => (1, Wire::Message(user_id(&peer))),
                    None => (2, Wire::Message(group)),
                };
                let request = with_header(
                    "BlockEntityRequest",
                    [addressed, (3, Wire::Bool(true)), (4, Wire::Bool(false))],
                );
                let response = self
                    .protobuf("block_entity", request, "BlockEntityResponse", 256 * 1024)
                    .await?;
                let state = status_reply(response, 2, conversation, member)?;
                if state.blocked == Some(false) {
                    return Err(CommandOutcome::Indeterminate);
                }
                affected.iter().map(|id| removed(id)).collect()
            }
            Plan::Leave => {
                let request = with_header(
                    "RemoveMembershipsRequest",
                    [
                        (1, Wire::List(vec![Wire::Message(member_id(member))])),
                        (2, Wire::Message(group)),
                    ],
                );
                let reply = self
                    .protobuf(
                        "remove_memberships",
                        request,
                        "RemoveMembershipsResponse",
                        256 * 1024,
                    )
                    .await?;
                let typed = proto::fields(reply).map_err(|_| CommandOutcome::Indeterminate)?;
                let rows = Fields::new(&typed).repeated(1);
                let [row] = rows.as_slice() else {
                    return Err(CommandOutcome::Indeterminate);
                };
                if !row
                    .nested(1)
                    .and_then(|id| id.nested(1))
                    .and_then(|user| user.text(1))
                    .is_some_and(|id| equivalent(id, member))
                    || row.integer(2).is_some_and(|reason| reason != 0)
                {
                    return Err(CommandOutcome::Indeterminate);
                }
                vec![removed(conversation)]
            }
            Plan::ClearHistory { payload, at } => {
                let reply = self
                    .api
                    .call_batch(
                        BatchRequest {
                            rpc: CLEAR_HISTORY_RPC,
                            source: "/app",
                            payload,
                        },
                        self.cookies,
                        self.shutdown.clone(),
                    )
                    .await
                    .map_err(|_| CommandOutcome::Indeterminate)?;
                if reply.status == 401 {
                    return Err(CommandOutcome::AuthenticationLost);
                }
                if reply.status != 200 || batch_answer(&reply.body, CLEAR_HISTORY_RPC).is_none() {
                    return Err(CommandOutcome::Indeterminate);
                }
                vec![
                    json!({"type":"conversationRemoved","conversationID":conversation,"historyBefore":at}),
                ]
            }
        };
        Ok(ActionEffect {
            events,
            hidden_through,
        })
    }
}

enum Plan {
    MarkUnread(i64),
    Hide(Option<i64>),
    Block {
        peer: Option<String>,
        affected: BTreeSet<String>,
    },
    Leave,
    ClearHistory {
        payload: Value,
        at: String,
    },
}

struct ActionEffect {
    events: Vec<Value>,
    hidden_through: Option<i64>,
}

#[derive(Default)]
struct ReadState {
    hidden: Option<i64>,
    blocked: Option<bool>,
}

fn status_reply(
    response: DynamicMessage,
    revision: u32,
    conversation: &str,
    member: &str,
) -> Result<ReadState, CommandOutcome> {
    let has_revision = response.has_field_by_number(revision);
    let typed = proto::fields(response).map_err(|_| CommandOutcome::Indeterminate)?;
    let Some(state) = Fields::new(&typed).nested(1) else {
        return if has_revision {
            Ok(ReadState::default())
        } else {
            Err(CommandOutcome::Indeterminate)
        };
    };
    if let Some(id) = state.nested(1) {
        if id.nested(2).is_some_and(|group| {
            !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation))
        }) {
            return Err(CommandOutcome::Indeterminate);
        }
        if id
            .nested(1)
            .and_then(|user| user.text(1))
            .is_some_and(|id| !id.is_empty() && !equivalent(id, member))
        {
            return Err(CommandOutcome::AuthenticationLost);
        }
    }
    Ok(ReadState {
        hidden: state.integer(9),
        blocked: state.boolean(15),
    })
}

fn direct_peer<'a>(row: &'a Value, member: &str) -> Option<&'a str> {
    if !matches!(
        row["kind"].as_str(),
        Some("directMessage" | "appDirectMessage")
    ) {
        return None;
    }
    let members = row["members"].as_array()?;
    let [first, second] = members.as_slice() else {
        return None;
    };
    let (first, second) = (
        first.as_str().filter(|id| !id.is_empty())?,
        second.as_str().filter(|id| !id.is_empty())?,
    );
    match (equivalent(first, member), equivalent(second, member)) {
        (true, false) => Some(second),
        (false, true) => Some(first),
        _ => None,
    }
}

fn own_membership(id: &Fields<'_, '_>, conversation: &str, member: &str) -> bool {
    let addressed = id.nested(3).is_some_and(|group| {
        conversation_id(&group).is_some_and(|id| equivalent(&id, conversation))
    }) || (id.nested(3).is_none()
        && id
            .nested(2)
            .and_then(|space| space.text(1))
            .zip(conversation.strip_prefix("space/"))
            .is_some_and(|(id, expected)| equivalent(id, expected)));
    addressed
        && id
            .nested(1)
            .and_then(|member| member.nested(1))
            .and_then(|user| user.text(1))
            .is_some_and(|id| equivalent(id, member))
}

fn with_header(name: &str, fields: impl IntoIterator<Item = (u32, Wire)>) -> Vec<u8> {
    proto::build(
        name,
        fields
            .into_iter()
            .chain([(100, Wire::Message(build_header()))]),
    )
    .encode_to_vec()
}

fn user_id(id: &str) -> DynamicMessage {
    proto::build("UserId", [(1, Wire::String(id.into()))])
}
fn member_id(id: &str) -> DynamicMessage {
    proto::build("MemberId", [(1, Wire::Message(user_id(id)))])
}
fn removed(id: &str) -> Value {
    json!({"type":"conversationRemoved","conversationID":id})
}
fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}
