use super::super::super::{
    conversation_id,
    directory::DirectLookup,
    labels::{Requests, failure},
    micros, proto,
    writes::group_id,
};
use super::super::{
    mapping,
    wire::{Group, decoding, enum_value},
};
use super::{
    ConversationWrite, overloaded, updated,
    wire::{user_id, with_header},
};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{
        EventCursor, OperationFailure,
        host::{
            journal, projection,
            provider::{commands::storage_failure, query::unchanged_since},
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
        parse_deadline,
    },
    storage::{Error, Storage},
};
use prost_reflect::{Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, vec, vec::Vec};

impl ConversationWrite {
    pub(super) async fn open_direct(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        peer: &str,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let baseline = {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .database
                .read(|storage| journal::checkpoint(storage, &self.provider.account))
                .map_err(storage_failure)?
        };
        let world = requests
            .scope
            .read_directory(
                requests.api,
                requests.cookies,
                requests.shutdown.clone(),
                now(),
            )
            .await
            .map_err(|_| provider_failure())?;
        let mut conversation = match world.direct_target(&self.viewer, peer) {
            DirectLookup::Existing(conversation) => conversation.clone(),
            DirectLookup::Unavailable => return Err(refusal(Failure::NotAuthorized)),
            DirectLookup::Ambiguous => return Err(decoding()),
            DirectLookup::Missing => {
                if !caller_present() {
                    return Err(overloaded());
                }
                self.claim(requests.scope, |storage| {
                    unchanged_since(storage, &baseline, |event| {
                        event["type"] == "gap" && event["scope"]["type"] != "conversation"
                    })
                })?;
                requests.create_direct(&self.viewer, peer).await?
            }
        };
        let id = conversation["id"].as_str().ok_or_else(decoding)?;
        let group = group_id(id).ok_or_else(decoding)?;
        let lane = {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let runtime = self
                .binding(&mut host)?
                .runtime
                .as_mut()
                .ok_or_else(overloaded)?;
            runtime.mutation_lanes.lane(id, None)
        };
        let _lane = lane.lock().await;
        if !self.claimed.get() {
            if !caller_present() {
                return Err(overloaded());
            }
            self.claim(requests.scope, |storage| {
                unchanged(storage, &baseline, &conversation)
            })?;
        } else {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let current = self
                .binding(&mut host)?
                .database
                .read(|storage| unchanged(storage, &baseline, &conversation))
                .map_err(storage_failure)?;
            if !current {
                return Err(overloaded());
            }
        }

        let confirmed_cutoff = requests.confirm_visibility(group, id, &self.viewer).await?;
        let retained = {
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .database
                .read(|storage| {
                    if !unchanged(storage, &baseline, &conversation)? {
                        return Err(Error::Conflict);
                    }
                    projection::conversation_history_cutoff(storage, id)
                })
                .map_err(storage_failure)?
        };
        retain_cutoff(&mut conversation, retained, confirmed_cutoff);
        let event = updated(&conversation);
        self.commit(requests.scope, conversation, Some(event), true)
    }
}

impl<C: CookieStore> Requests<'_, '_, C> {
    async fn create_direct(&mut self, viewer: &str, peer: &str) -> Result<Value, OperationFailure> {
        let user = user_id(peer);
        let invitee = proto::build("InviteeInfo", [(1, Wire::Message(user.clone()))]);
        let request = with_header(
            "CreateDmRequest",
            [
                (1, Wire::List(vec![Wire::Message(user)])),
                (7, Wire::List(vec![Wire::Message(invitee)])),
            ],
        );
        let (reply, raw) = self
            .call_bytes(
                "create_dm",
                "CreateDmResponse",
                request.encode_to_vec(),
                false,
            )
            .await?;
        let response = proto::fields(reply).map_err(|_| decoding())?;
        let fields = Fields::new(&response);
        let dm = fields.nested(1).ok_or_else(decoding)?;
        let id = dm
            .nested(1)
            .and_then(|group| conversation_id(&group))
            .filter(|id| id.starts_with("dm/") && id.len() <= 1024)
            .ok_or_else(decoding)?;
        let encoded_group = proto::repeated_parts(&raw, 1)
            .map_err(|_| decoding())?
            .concat();
        let kind = enum_value(&dm, &encoded_group, 33, |n| matches!(n, 0..=7 | 10));
        let kind = match kind {
            0 | 1 | 6 => "directMessage",
            2 => "appDirectMessage",
            _ => return Err(decoding()),
        };
        if dm
            .nested(12)
            .is_some_and(|state| state.boolean(15) == Some(true) || state.integer(16) == Some(3))
        {
            return Err(refusal(Failure::NotAuthorized));
        }
        if !fields
            .repeated(4)
            .iter()
            .all(|row| addressed(row, &id, viewer, peer))
        {
            return Err(decoding());
        }
        let cutoff = dm
            .nested(12)
            .and_then(|state| positive_cutoff(&state))
            .and_then(micros);
        let group = Group {
            response,
            encoded_group,
            encoded_audiences: Vec::new(),
            state: 2,
        };
        let mut result = mapping::conversation(&group, &id, None, now());
        result["kind"] = json!(kind);
        result["members"] = json!([viewer, peer]);
        if let Some(cutoff) = cutoff {
            result["historyClearedBefore"] = json!(cutoff);
        }
        Ok(result)
    }

    pub(super) async fn confirm_visibility(
        &mut self,
        group: prost_reflect::DynamicMessage,
        conversation: &str,
        viewer: &str,
    ) -> Result<Option<i64>, OperationFailure> {
        let response = self
            .call(
                "hide_group",
                "HideGroupResponse",
                with_header(
                    "HideGroupRequest",
                    [(1, Wire::Message(group)), (2, Wire::Bool(false))],
                ),
                false,
            )
            .await?;
        let typed = proto::fields(response).map_err(|_| decoding())?;
        let fields = Fields::new(&typed);
        let Some(read) = fields.nested(1) else {
            return if fields.nested(3).is_some() {
                Ok(None)
            } else {
                Err(decoding())
            };
        };
        if read.integer(9).is_some_and(|value| value != 0)
            || read.boolean(15) == Some(true)
            || read.integer(16) == Some(3)
        {
            return Err(failure("operationUnknown"));
        }
        if let Some(address) = read.nested(1) {
            if address.nested(2).is_some_and(|group| {
                !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation))
            }) {
                return Err(decoding());
            }
            if address
                .nested(1)
                .and_then(|user| user.text(1))
                .is_some_and(|id| !id.is_empty() && !equivalent(id, viewer))
            {
                return Err(decoding());
            }
        }
        Ok(positive_cutoff(&read))
    }
}

fn positive_cutoff(state: &Fields<'_, '_>) -> Option<i64> {
    state.integer(14).filter(|&value| value > 0)
}

fn addressed(row: &Fields<'_, '_>, conversation: &str, viewer: &str, peer: &str) -> bool {
    let Some(address) = row.nested(1) else {
        return false;
    };
    if address.nested(3).is_some_and(|group| {
        !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation))
    }) {
        return false;
    }
    address
        .nested(1)
        .and_then(|member| member.nested(1))
        .and_then(|user| user.text(1))
        .is_some_and(|id| equivalent(id, viewer) || equivalent(id, peer))
}

pub(super) fn retain_cutoff(
    conversation: &mut Value,
    retained: Option<String>,
    confirmed: Option<i64>,
) {
    for cutoff in retained.into_iter().chain(confirmed.and_then(micros)) {
        let current = conversation["historyClearedBefore"]
            .as_str()
            .and_then(|value| parse_deadline(value).ok());
        if parse_deadline(&cutoff).ok() > current {
            conversation["historyClearedBefore"] = json!(cutoff);
        }
    }
}

pub(super) fn unchanged(
    storage: &Storage<'_>,
    baseline: &EventCursor,
    row: &Value,
) -> Result<bool, Error> {
    let id = row["id"].as_str().ok_or(Error::Codec)?;
    let scoped = |value: &Value| value.as_str().is_some_and(|value| equivalent(value, id));
    let members = direct_members(row);
    let changed = |other: &Value| {
        scoped(&other["id"]) && (other["kind"] != row["kind"] || direct_members(other) != members)
    };
    unchanged_since(storage, baseline, |event| match event["type"].as_str() {
        Some("conversationRemoved" | "membersChanged") => scoped(&event["conversationID"]),
        Some("conversationUpdated" | "conversationClassified") => changed(&event["conversation"]),
        Some("conversationsChanged") => event["conversations"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(changed)),
        Some("historyInvalidated") => event["conversationIDs"]
            .as_array()
            .is_none_or(|ids| ids.iter().any(scoped)),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || scoped(&event["scope"]["conversationID"])
        }
        _ => false,
    })
}

fn direct_members(row: &Value) -> BTreeSet<String> {
    row["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|member| member.as_str().map(identity))
        .collect()
}
