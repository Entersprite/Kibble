use super::{
    GoogleLiveSession, conversation_id,
    history::{identifier, require_conversation},
    labels::Requests,
    message_read::group,
    proto,
    recovery::build_header,
    web_url::https_avatar,
    writes::group_id,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    pblite::Fields,
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session, encode_reply,
            provider::{commands::until_deadline, media, seconds},
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, sync::Arc, vec, vec::Vec};
use tokio::sync::watch;

enum Read {
    Search(String),
    Membership {
        conversation: String,
        member: String,
    },
}

impl Read {
    fn decode(request: &Request) -> Result<Self, OperationFailure> {
        if request.operation == "searchPeople" {
            let query = request.payload["query"]
                .as_str()
                .filter(|query| query.len() <= 4096)
                .ok_or_else(invalid)?;
            return Ok(Self::Search(query.into()));
        }
        let conversation = identifier(&request.payload["conversationID"])?;
        group(conversation).ok_or_else(invalid)?;
        let member = identifier(&request.payload["memberID"])?;
        Ok(Self::Membership {
            conversation: conversation.into(),
            member: member.into(),
        })
    }

    fn check_conversation(&self, binding: &mut Binding) -> Result<(), OperationFailure> {
        if let Self::Membership { conversation, .. } = self {
            require_conversation(binding, conversation)?;
        }
        Ok(())
    }
}

pub struct PeopleRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    read: Read,
    _permit: Arc<()>,
}

impl PeopleRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, at)?;
        let read = Read::decode(request)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        read.check_conversation(binding)?;
        let channel = current_channel(binding).ok_or_else(overloaded)?;
        let permit = host.provider_work(&provider.account)?;
        Ok(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            read,
            _permit: permit,
        })
    }

    pub(in crate::service_wire::host) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.provider.account == provider.account && self.provider.ticket == provider.ticket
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
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            Ok(self
                .binding(&mut host)?
                .runtime
                .as_ref()
                .ok_or_else(overloaded)?
                .channel_changes())
        })();
        let mut request = Requests {
            scope,
            api,
            cookies,
            shutdown: shutdown.clone(),
        };
        let answer = match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => Err(overloaded()),
                _ = connection.wait_for(|link| link.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
                answer = self.execute(&mut request) => answer,
            },
        };
        encode_reply(self.header, answer)
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        if current_channel(binding) != Some(self.channel) {
            return Err(overloaded());
        }
        self.read.check_conversation(binding)?;
        Ok(binding)
    }

    async fn execute(
        &self,
        request: &mut Requests<'_, '_, impl CookieStore>,
    ) -> Result<Value, OperationFailure> {
        match &self.read {
            Read::Search(query) => {
                let answer = request
                    .api
                    .list_people(query, request.cookies, request.shutdown.clone(), || {
                        now().timestamp()
                    })
                    .await
                    .map_err(|_| provider_failure())?;
                if answer.status != 200 {
                    return Err(OperationFailure {
                        code: "providerFailure".into(),
                        details: Some(json!({
                            "type":"server", "status":answer.status, "message":"The directory search failed."
                        })),
                    });
                }
                let mut page = json!({"members": people(&answer.body)});
                let mut host = request.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?
                    .database
                    .write(|storage| {
                        media::index_query_profiles(storage, &page, seconds(now()))?;
                        storage.trim_media_catalog()
                    })
                    .map_err(|_| provider_failure())?;
                Ok(page["members"].take())
            }
            Read::Membership {
                conversation,
                member,
            } => {
                let state = if conversation.starts_with("space/") {
                    room_membership(request, conversation, member).await?
                } else {
                    direct_membership(request, conversation, member).await?
                };
                let mut host = request.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?;
                Ok(json!({"state":state}))
            }
        }
    }
}

fn current_channel(binding: &Binding) -> Option<Ticket> {
    binding
        .runtime
        .as_ref()?
        .channel_changes()
        .borrow()
        .map(|link| link.channel)
}

fn people(body: &[u8]) -> Vec<Value> {
    let body = body.strip_prefix(b")]}'").unwrap_or(body);
    let Ok(page) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(rows) = page[0].as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            if row[2] != "PERSON" {
                return None;
            }
            let person = &row[3];
            let id = person[0]
                .as_str()
                .filter(|id| id.len() == 21 && id.bytes().all(|byte| byte.is_ascii_digit()))?;
            let name = person[2][0][1].as_str().filter(|name| !name.is_empty());
            let email = row[0].as_str().filter(|email| !email.is_empty());
            if name.is_none() && email.is_none() {
                return None;
            }
            let mut result = json!({
                "id":id, "kind":"human", "displayName":name, "email":email,
                "avatarURL":person[3][0][1].as_str().and_then(https_avatar),
            });
            result.as_object_mut()?.retain(|_, value| !value.is_null());
            Some(result)
        })
        .take(40)
        .collect()
}

async fn room_membership(
    request: &mut Requests<'_, '_, impl CookieStore>,
    conversation: &str,
    member: &str,
) -> Result<&'static str, OperationFailure> {
    let request_body = membership_request(conversation, member).ok_or_else(invalid)?;
    let response = request
        .call(
            "get_membership",
            "GetMembershipResponse",
            request_body,
            true,
        )
        .await?;
    let decoded = proto::fields(response).map_err(|_| provider_failure())?;
    let rows = Fields::new(&decoded).repeated(2);
    let mut addressed = rows.iter().filter_map(|row| {
        let id = row.nested(1)?;
        let returned_member = id.nested(1)?.nested(1)?.text(1)?;
        if !equivalent(returned_member, member) {
            return None;
        }
        let group = id.nested(3).and_then(|group| conversation_id(&group));
        let space = id.nested(2).and_then(|space| space.text(1));
        if (group.is_none() && space.is_none())
            || group
                .as_deref()
                .is_some_and(|id| !equivalent(id, conversation))
            || space.is_some_and(|raw| {
                !conversation
                    .strip_prefix("space/")
                    .is_some_and(|id| equivalent(id, raw))
            })
        {
            return None;
        }
        row.integer(3)
    });
    let result = match addressed.next() {
        Some(2) => "member",
        Some(1 | 3 | 4 | 6) => "notMember",
        _ => "unknown",
    };
    Ok(if addressed.next().is_none() {
        result
    } else {
        "unknown"
    })
}

pub(super) fn membership_request(conversation: &str, member: &str) -> Option<DynamicMessage> {
    let user = proto::build("UserId", [(1, Wire::String(member.into()))]);
    let member = proto::build("MemberId", [(1, Wire::Message(user))]);
    let membership = proto::build(
        "MembershipId",
        [
            (1, Wire::Message(member)),
            (3, Wire::Message(group_id(conversation)?)),
        ],
    );
    Some(proto::build(
        "GetMembershipRequest",
        [
            (2, Wire::List(vec![Wire::Message(membership)])),
            (100, Wire::Message(build_header())),
        ],
    ))
}

async fn direct_membership(
    request: &mut Requests<'_, '_, impl CookieStore>,
    conversation: &str,
    member: &str,
) -> Result<&'static str, OperationFailure> {
    let Some(members) = direct_pair(request, conversation).await? else {
        return Ok("unknown");
    };
    Ok(if members.contains(&identity(member)) {
        "member"
    } else {
        "notMember"
    })
}

pub(super) async fn direct_pair(
    request: &mut Requests<'_, '_, impl CookieStore>,
    conversation: &str,
) -> Result<Option<BTreeSet<String>>, OperationFailure> {
    let world = request
        .scope
        .read_directory(
            request.api,
            request.cookies,
            request.shutdown.clone(),
            now(),
        )
        .await
        .map_err(|_| provider_failure())?;
    let Some((_, row)) = world
        .action_rows()
        .find(|(id, row)| equivalent(id, conversation) && row["kind"] == "directMessage")
    else {
        return Ok(None);
    };
    let Some(members) = row["members"].as_array() else {
        return Ok(None);
    };
    let distinct: BTreeSet<_> = members
        .iter()
        .filter_map(Value::as_str)
        .map(identity)
        .collect();
    Ok((distinct.len() == 2).then_some(distinct))
}

fn invalid() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}
