use super::{
    ConversationRead, GoogleLiveSession, Page, Requests, current_channel, group_id, invalid, now,
    overloaded, provider_failure,
    wire::{Group, decoding},
};
use crate::{
    channel_http::{
        CookieStore, GoogleRpc,
        meet::{Configuration, JoinResolution, MeetingLinks, normalized_code},
    },
    pblite::Fields,
    service::Failure,
    service_wire::{
        EventCursor, OperationFailure, encode_deadline,
        host::{
            journal, projection,
            provider::{
                google::{call_message, people::direct_pair, proto, recovery::build_header},
                query::unchanged_since,
            },
            records::{equivalent, identity},
            refusal,
        },
    },
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, vec, vec::Vec};
use tokio::sync::watch;

pub(super) async fn availability(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    target: &ConversationRead,
) -> Result<Page, OperationFailure> {
    let first = current(requests, target).await?;
    let mut value = observation(&target.id, first.as_ref())?;
    if value["status"] == "active" {
        let roster = participants(requests, target).await.ok();
        // A roster only describes the same full call integration observed on
        // both sides of the fetch. A reused meeting code proves nothing.
        let last = current(requests, target).await?;
        value = observation(&target.id, last.as_ref())?;
        if first == last {
            if let Some((people, count)) = roster {
                value["participants"] = json!(people);
                value["totalParticipants"] = json!(count);
            }
        }
    }
    Ok(Page {
        value,
        profiles: Vec::new(),
    })
}

async fn current(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    target: &ConversationRead,
) -> Result<Option<DynamicMessage>, OperationFailure> {
    let group = requests
        .group_details(&target.group, &target.id)
        .await?
        .ok_or_else(decoding)?;
    if group.state != 2 || group.group_message(1, "GroupId")? != target.group {
        return Err(decoding());
    }

    Ok(match integration(&group)? {
        Integration::Known(call) => Some(call),
        _ => None,
    })
}

enum Integration {
    Absent,
    Unknown,
    Known(DynamicMessage),
}

fn integration(group: &Group) -> Result<Integration, OperationFailure> {
    let mut calls = proto::repeated_parts(&group.encoded_group, 29)
        .map_err(|_| decoding())?
        .into_iter()
        .map(|bytes| proto::decode("SpaceIntegrationPayload", bytes).map_err(|_| decoding()))
        .filter_map(|envelope| match envelope {
            Ok(envelope) if is_call(&envelope) || envelope.has_field_by_number(105) => {
                Some(Ok(envelope))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        });
    match (calls.next().transpose()?, calls.next().transpose()?) {
        (Some(mut envelope), None) if is_call(&envelope) => {
            match envelope.take_field_by_number(105) {
                Some(Wire::Message(call)) => Ok(Integration::Known(call)),
                _ => Ok(Integration::Unknown),
            }
        }
        (None, None) => Ok(Integration::Absent),
        _ => Ok(Integration::Unknown),
    }
}

fn is_call(envelope: &DynamicMessage) -> bool {
    envelope.get_field_by_number(1).as_deref() == Some(&Wire::I32(5))
}

pub(in crate::service_wire::host) async fn prepare(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    plan: CallPlan<'_>,
) -> Result<(String, JoinResolution, Configuration), OperationFailure> {
    let CallPlan {
        id,
        joining,
        peer,
        offered,
    } = plan;
    let group = group_id(id).ok_or_else(invalid)?;
    let (mut changes, channel, baseline, row, viewer) = {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let (record, binding) = host
            .provider_binding(scope.provider)
            .map_err(|_| overloaded())?;
        let channel = current_channel(binding).ok_or_else(overloaded)?;
        let changes = binding
            .runtime
            .as_ref()
            .ok_or_else(overloaded)?
            .channel_changes();
        let (baseline, row) = binding
            .database
            .read(|storage| {
                Ok((
                    journal::checkpoint(storage, &scope.provider.account)?,
                    projection::conversation_row(storage, id)?,
                ))
            })
            .map_err(|_| provider_failure())?;
        (
            changes,
            channel,
            baseline,
            row.ok_or_else(invalid)?,
            record.self_id,
        )
    };
    let kind = row["kind"]
        .as_str()
        .filter(|kind| match peer {
            Some(peer) => {
                let members = member_ids(&row["members"]);
                *kind == "directMessage"
                    && members.len() == 2
                    && members.contains(peer)
                    && members.contains(viewer.as_str())
            }
            None => matches!(*kind, "space" | "groupDirectMessage"),
        })
        .ok_or_else(invalid)?;
    let target = ConversationTarget {
        id,
        kind,
        group,
        row: &row,
        baseline,
        peer,
        viewer: &viewer,
    };
    let mut requests = Requests {
        scope,
        api,
        cookies,
        shutdown,
    };
    tokio::select! {
        biased;
        _ = changes.wait_for(|link| link.is_none_or(|link| link.channel != channel)) => Err(overloaded()),
        result = target.resolve(&mut requests, joining, offered) => result,
    }
}

pub(in crate::service_wire::host) struct CallPlan<'a> {
    pub id: &'a str,
    pub joining: bool,
    pub peer: Option<&'a str>,
    pub offered: Option<&'a str>,
}

struct ConversationTarget<'a> {
    id: &'a str,
    kind: &'a str,
    group: DynamicMessage,
    row: &'a Value,
    baseline: EventCursor,
    peer: Option<&'a str>,
    viewer: &'a str,
}

impl ConversationTarget<'_> {
    async fn group(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
    ) -> Result<Group, OperationFailure> {
        let details = requests
            .group_details(&self.group, self.id)
            .await?
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        if details.state != 2
            || details.group_message(1, "GroupId")? != self.group
            || !matches!(
                (self.kind, details.kind()),
                ("space", 4 | 5 | 7) | ("groupDirectMessage", 3) | ("directMessage", 1)
            )
        {
            return Err(refusal(Failure::NotAuthorized));
        }
        if let Some(peer) = self.peer {
            if !direct_pair(requests, self.id)
                .await?
                .is_some_and(|members| {
                    members.contains(&identity(self.viewer)) && members.contains(&identity(peer))
                })
            {
                return Err(refusal(Failure::NotAuthorized));
            }
        }
        Ok(details)
    }

    fn check_membership(&self, scope: &GoogleLiveSession<'_>) -> Result<(), OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let (_, binding) = host
            .provider_binding(scope.provider)
            .map_err(|_| overloaded())?;
        let current = binding
            .database
            .read(|storage| {
                unchanged_since(storage, &self.baseline, |event| {
                    membership_changed(event, self.id, self.row)
                })
            })
            .map_err(|_| provider_failure())?;
        if !current {
            return Err(overloaded());
        }
        Ok(())
    }

    async fn resolve(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        joining: bool,
        offered: Option<&str>,
    ) -> Result<(String, JoinResolution, Configuration), OperationFailure> {
        let first = self.group(requests).await?;
        if let Some(offered) = offered {
            self.check_membership(requests.scope)?;
            let (resolution, configuration) = MeetingLinks {
                api: requests.api,
                cookies: requests.cookies,
                shutdown: requests.shutdown.clone(),
            }
            .resolve_conversation(self.id, Some(offered), false)
            .await
            .map_err(|_| provider_failure())?;
            self.group(requests).await?;
            self.check_membership(requests.scope)?;
            return Ok((String::new(), resolution, configuration));
        }
        let directed = self.peer.is_some() && !joining;
        let before = if directed {
            Integration::Absent
        } else {
            integration(&first)?
        };
        self.check_membership(requests.scope)?;
        let existing: Option<String> = match &before {
            Integration::Known(call) => {
                let advertised = observation(self.id, Some(call))?;
                match advertised["status"].as_str() {
                    Some("active") => Some(
                        advertised["reference"]
                            .as_str()
                            .filter(|reference| call_message::valid_reference(reference))
                            .ok_or_else(provider_failure)?
                            .into(),
                    ),
                    Some("inactive") if !joining => None,
                    _ => return Err(provider_failure()),
                }
            }
            Integration::Absent if !joining => None,
            _ => return Err(provider_failure()),
        };
        let (_, raw) = self.id.split_once('/').ok_or_else(invalid)?;
        let (resolution, configuration) = MeetingLinks {
            api: requests.api,
            cookies: requests.cookies,
            shutdown: requests.shutdown.clone(),
        }
        .resolve_conversation(raw, existing.as_deref(), directed)
        .await
        .map_err(|_| provider_failure())?;
        let after = self.group(requests).await?;
        self.check_membership(requests.scope)?;
        if directed {
            return Ok((String::new(), resolution, configuration));
        }
        let integration = integration(&after)?;
        let valid = match (existing, before, integration) {
            (Some(_), Integration::Known(before), Integration::Known(after)) => before == after,
            (None, _, Integration::Absent) => true,
            (None, _, Integration::Known(after)) => {
                let current = observation(self.id, Some(&after))?;
                current["status"] == "inactive"
                    || (current["status"] == "active"
                        && current["reference"].as_str() == normalized_code(&resolution.url))
            }
            _ => false,
        };
        if !valid {
            return Err(provider_failure());
        }
        let details = after.fields();
        let title = details
            .text(2)
            .filter(|title| (1..=1024).contains(&title.len()))
            .unwrap_or("Group call")
            .into();
        Ok((title, resolution, configuration))
    }
}

fn membership_changed(event: &Value, id: &str, baseline: &Value) -> bool {
    let addressed = |value: &Value| value.as_str().is_some_and(|value| equivalent(value, id));
    let differs = |row: &Value| {
        row["kind"] != baseline["kind"]
            || row["members"].as_array().is_some_and(|members| {
                !members.is_empty()
                    && member_ids(&row["members"]) != member_ids(&baseline["members"])
            })
    };
    match event["type"].as_str() {
        Some("conversationUpdated") => {
            addressed(&event["conversation"]["id"]) && differs(&event["conversation"])
        }
        Some("conversationClassified") => addressed(&event["conversation"]["id"]),
        Some("conversationRemoved" | "membersChanged") => addressed(&event["conversationID"]),
        Some("conversationsChanged") => event["conversations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| addressed(&row["id"])))
            .is_none_or(differs),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || addressed(&event["scope"]["conversationID"])
        }
        _ => false,
    }
}

fn member_ids(value: &Value) -> BTreeSet<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn observation(id: &str, call: Option<&DynamicMessage>) -> Result<Value, OperationFailure> {
    let mut value = json!({
        "conversationID":id,
        "checkedAt":encode_deadline(now()).map_err(|_| decoding())?,
        "status":"unavailable",
    });
    let Some(call) = call else { return Ok(value) };
    let fields = proto::fields(call.clone()).map_err(|_| decoding())?;
    let call = Fields::new(&fields);
    let meet = call.nested(1).and_then(|metadata| metadata.nested(1));
    let meeting_type = meet.as_ref().and_then(|meet| meet.integer(3));
    value["status"] = json!(match (call.integer(2), meeting_type) {
        (Some(2 | 3), _) => "inactive",
        (Some(1), Some(1)) => "active",
        _ => "unrecognized",
    });
    if let Some(meet) = meet {
        let code = meet.text(1);
        let mut reference = code.filter(|code| call_message::valid_reference(code));
        if let Some((url, path)) = call_message::join_url(meet.text(2), reference) {
            value["joinURL"] = json!(url);
            if code.is_none() {
                reference = Some(path);
            }
        }
        if let Some(reference) = reference {
            value["reference"] = json!(reference);
        }
    }
    if let Some(timestamp) = call.nested(3) {
        if let Some(date) = call_message::timestamp_date(&timestamp).map_err(|_| decoding())? {
            value["participantsChangedAt"] = json!(date);
        }
    }
    Ok(value)
}

async fn participants(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    target: &ConversationRead,
) -> Result<(Vec<Value>, i64), OperationFailure> {
    if target
        .id
        .split_once('/')
        .is_none_or(|(_, id)| id.len() > 128)
    {
        return Err(decoding());
    }
    let response = requests
        .call(
            "get_call_data",
            "GetCallDataResponse",
            proto::build(
                "GetCallDataRequest",
                [
                    (1, Wire::Message(target.group.clone())),
                    (2, Wire::List(vec![Wire::I32(1)])),
                    (100, Wire::Message(build_header())),
                ],
            ),
            false,
        )
        .await?;
    let fields = proto::fields(response).map_err(|_| decoding())?;
    let list = Fields::new(&fields).nested(1).ok_or_else(decoding)?;
    let count = list.integer_in(2, 0..=10_000).ok_or_else(decoding)?;
    let users = list.repeated(1);
    let anonymous = list.repeated(4);
    if users.len() > 256 || anonymous.len() > 256 || users.len() + anonymous.len() > count as usize
    {
        return Err(decoding());
    }
    let mut seen = BTreeSet::new();
    let mut people = Vec::with_capacity(users.len() + anonymous.len());
    for user in users {
        let id = user
            .text(1)
            .filter(|id| (1..=128).contains(&id.len()))
            .ok_or_else(decoding)?;
        if !seen.insert(identity(id)) {
            return Err(decoding());
        }
        people.push(json!({"memberID":id}));
    }
    for user in anonymous {
        let name = user.text(1).unwrap_or_default();
        if name.len() > 1024 {
            return Err(decoding());
        }
        people.push(if name.is_empty() {
            json!({})
        } else {
            json!({"displayName":name})
        });
    }
    Ok((people, count))
}
