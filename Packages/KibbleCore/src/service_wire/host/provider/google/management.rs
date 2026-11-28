mod apps;
pub(in crate::service_wire::host) mod calls;
mod conversion;
mod directory;
mod email;
mod mapping;
pub(in crate::service_wire::host) mod mutation;
mod notification;
mod preview;
mod web;
mod webhooks;
pub(super) mod wire;

use super::{GoogleLiveSession, history::identifier, labels::Requests, writes::group_id};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session, encode_reply, journal,
            projection,
            provider::{commands::until_deadline, query::unchanged_since, seconds},
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use prost_reflect::DynamicMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::BTreeSet,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use tokio::sync::watch;

const MAX_TOKEN_BYTES: usize = 4096;
const MAX_CURSOR_BYTES: usize = 16384;

#[derive(Deserialize, Serialize)]
struct Cursor {
    runtime: String,
    key: String,
    token: String,
}

enum Work {
    Conversation(Box<ConversationRead>),
    Directory(directory::Query, Option<String>),
    Notification(Box<notification::Write>),
}

struct ConversationRead {
    id: String,
    group: DynamicMessage,
    kind: ConversationReadKind,
}

enum ConversationReadKind {
    Details,
    CallAvailability,
    ConversionConsequences,
    Email,
    Integrations,
    SearchApps(String),
    WebhookURL(String),
    Participants(Option<String>),
    Preview,
}

pub struct ManagementRequest {
    header: Header,
    provider: ProviderHandle,
    runtime: String,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    self_id: String,
    work: Work,
    _permit: Arc<()>,
}

impl ManagementRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        at: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let (account, provider) = host.provider_target(request, context, at)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let channel = current_channel(binding).ok_or_else(overloaded)?;
        let status = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let runtime = status.generation_id().to_string();
        let work = if matches!(
            request.operation.as_str(),
            "setNotificationSetting" | "setConversationMute"
        ) {
            Work::Notification(Box::new(notification::Write::decode(request, status, at)?))
        } else if request.operation == "browseSpaces" {
            let query = directory::Query::decode(&request.payload["query"])?;
            let token = decode_cursor(&request.payload["cursor"], &runtime, &query.key()?)?;
            query.check_token(token.as_deref())?;
            Work::Directory(query, token)
        } else {
            let id = identifier(&request.payload["conversationID"])?;
            let group = group_id(id).ok_or_else(invalid)?;
            let kind = match request.operation.as_str() {
                "getConversationDetails" => ConversationReadKind::Details,
                "getCallAvailability" => ConversationReadKind::CallAvailability,
                "getConversionConsequences" if status.supports_batch() => {
                    ConversationReadKind::ConversionConsequences
                }
                "getConversionConsequences" => return Err(refusal(Failure::UnsupportedOperation)),
                "getConversationEmail" => ConversationReadKind::Email,
                "getConversationIntegrations" if status.supports_batch() => {
                    ConversationReadKind::Integrations
                }
                "searchConversationApps" if status.supports_batch() => {
                    let query = request.payload["query"]
                        .as_str()
                        .filter(|query| query.encode_utf16().count() <= 256)
                        .ok_or_else(invalid)?;
                    ConversationReadKind::SearchApps(query.into())
                }
                "getWebhookDeliveryURL" if status.supports_batch() => {
                    let token = identifier(&request.payload["webhookID"])?;
                    let reference = webhooks::reference(token, &web::WebGroup::new(id)?)?;
                    ConversationReadKind::WebhookURL(reference)
                }
                "getConversationPreview" if id.starts_with("space/") => {
                    ConversationReadKind::Preview
                }
                "getConversationPreview" => return Err(refusal(Failure::UnsupportedOperation)),
                "getParticipants" => ConversationReadKind::Participants(decode_cursor(
                    &request.payload["cursor"],
                    &runtime,
                    &identity(id),
                )?),
                _ => return Err(refusal(Failure::UnsupportedOperation)),
            };
            Work::Conversation(Box::new(ConversationRead {
                id: id.into(),
                group,
                kind,
            }))
        };
        let permit = host.provider_work(&provider.account)?;
        Ok(Self {
            header: request.header.clone(),
            provider,
            runtime,
            channel,
            deadline: request.deadline,
            self_id: account.self_id,
            work,
            _permit: permit,
        })
    }

    pub(in crate::service_wire::host) fn is_write(&self) -> bool {
        matches!(self.work, Work::Notification(_))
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

    pub(in crate::service_wire::host) async fn run<C: CookieStore + Clone>(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut C,
        mut shutdown: watch::Receiver<bool>,
        caller_present: impl Fn() -> bool,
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
        let mut requests = Requests {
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
                answer = self.execute(&mut requests, caller_present) => answer,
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
        Ok(binding)
    }

    async fn execute(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore + Clone>,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        match &self.work {
            Work::Notification(write) => {
                self.write_notification(requests, write, caller_present)
                    .await
            }
            Work::Directory(query, token) => {
                self.directory(requests, query, token.as_deref()).await
            }
            Work::Conversation(target) => self.execute_conversation(requests, target).await,
        }
    }

    async fn execute_conversation(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        target: &ConversationRead,
    ) -> Result<Value, OperationFailure> {
        for _ in 0..3 {
            let (baseline, row, discovered) = {
                let mut host = requests.scope.host().map_err(|_| overloaded())?;
                let binding = self.binding(&mut host)?;
                let discovered = binding
                    .runtime
                    .as_ref()
                    .ok_or_else(overloaded)?
                    .discovered_spaces
                    .contains(&identity(&target.id));
                binding
                    .database
                    .read(|storage| {
                        Ok((
                            journal::checkpoint(storage, &self.provider.account)?,
                            projection::conversation_row(storage, &target.id)?,
                            discovered,
                        ))
                    })
                    .map_err(|_| provider_failure())?
            };
            let mut page = match &target.kind {
                ConversationReadKind::CallAvailability => {
                    calls::availability(requests, target).await?
                }
                ConversationReadKind::Details
                | ConversationReadKind::ConversionConsequences
                | ConversationReadKind::Email
                | ConversationReadKind::Integrations
                | ConversationReadKind::SearchApps(_)
                | ConversationReadKind::WebhookURL(_) => {
                    let view = requests
                        .group_view(
                            &target.group,
                            &target.id,
                            &self.self_id,
                            row.clone(),
                            discovered,
                        )
                        .await?;
                    match &target.kind {
                        ConversationReadKind::Integrations => {
                            let mut page =
                                webhooks::integrations(requests, &target.id, &view).await?;
                            apps::add_installed(
                                requests,
                                &target.group,
                                &target.id,
                                &view,
                                &mut page,
                            )
                            .await?;
                            page
                        }
                        ConversationReadKind::SearchApps(query) => {
                            apps::search(requests, &target.group, &target.id, &view, query).await?
                        }
                        kind => {
                            let value = match kind {
                                ConversationReadKind::ConversionConsequences => {
                                    conversion::consequences(&view)?
                                }
                                ConversationReadKind::Email => {
                                    email::get(requests, &target.group, &target.id, &view).await?
                                }
                                ConversationReadKind::WebhookURL(reference) => {
                                    webhooks::delivery(requests, &target.id, reference, &view)
                                        .await?
                                }
                                _ => view.details(),
                            };
                            Page {
                                value,
                                profiles: Vec::new(),
                            }
                        }
                    }
                }
                ConversationReadKind::Participants(previous) => {
                    self.participants(requests, target, previous.as_deref())
                        .await?
                }
                ConversationReadKind::Preview => target.preview(requests).await?,
            };
            let members: BTreeSet<_> = page.member_ids().map(identity).collect();
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let committed = self
                .binding(&mut host)?
                .database
                .write(|storage| {
                    if !unchanged_since(storage, &baseline, |event| {
                        affects(event, &target.id, row.as_ref(), &members)
                    })? {
                        return Ok(false);
                    }
                    target.register(storage, &mut page, seconds(now()))?;
                    Ok(true)
                })
                .map_err(|_| provider_failure())?;
            if committed {
                return Ok(page.value);
            }
        }
        Err(overloaded())
    }

    async fn participants(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        target: &ConversationRead,
        previous: Option<&str>,
    ) -> Result<Page, OperationFailure> {
        let wire::Roster { members, next } = requests
            .participant_page(&target.group, &target.id, previous)
            .await?;
        let people: Vec<_> = members.iter().filter(|member| member.human()).collect();
        let profiles = requests
            .profiles(
                people.iter().filter_map(|member| member.id.as_deref()),
                Some(&self.self_id),
            )
            .await?;
        let caps = requests
            .scoped_permissions(&target.group, &self.self_id)
            .await?;
        let viewer = people.iter().find(|member| member.is(&self.self_id));
        let owner = if let Some(viewer) = viewer {
            viewer.joined_owner()
        } else if caps.grants(2) || people.iter().any(|member| member.role == 4) {
            requests
                .addressed_membership(&target.id, &self.self_id)
                .await?
                .is_some_and(|member| member.joined_owner())
        } else {
            false
        };
        let self_role = owner
            && viewer.is_some()
            && requests
                .other_owner(&target.group, &target.id, &self.self_id)
                .await?;
        let participants: Vec<_> = people
            .iter()
            .map(|member| {
                mapping::participant(member, &profiles, &self.self_id, &caps, owner, self_role)
            })
            .collect();
        let next = next
            .as_deref()
            .map(|token| encode_cursor(&self.runtime, &identity(&target.id), token))
            .transpose()?;
        let profiles = participants
            .iter()
            .map(|row| row["member"].clone())
            .collect();
        Ok(Page {
            value: json!({"participants":participants,"nextCursor":next}),
            profiles,
        })
    }
}

struct GroupView {
    group: wire::Group,
    conversation: Value,
    caps: wire::Permissions,
    actions: BTreeSet<&'static str>,
    access: &'static str,
    settings: Option<Value>,
}

impl GroupView {
    fn details(self) -> Value {
        mapping::details(
            &self.group,
            self.conversation,
            self.group.state,
            self.actions,
            self.access,
            self.settings,
        )
    }
}

impl<C: CookieStore> Requests<'_, '_, C> {
    async fn group_view(
        &mut self,
        group: &DynamicMessage,
        id: &str,
        viewer: &str,
        cached: Option<Value>,
        discovered: bool,
    ) -> Result<GroupView, OperationFailure> {
        let found = self
            .group_details(group, id)
            .await?
            .ok_or_else(wire::decoding)?;
        let conversation = mapping::conversation(&found, id, cached, now());
        let joined = found.state == 2;
        let caps = if joined {
            self.scoped_permissions(group, viewer).await?
        } else {
            wire::Permissions::default()
        };
        let kind = conversation["kind"].as_str().unwrap_or("provider");
        let mut actions = mapping::conversation_actions(&caps, kind, found.state);
        if !self.api.supports_batch() {
            for action in webhooks::ACTIONS {
                actions.remove(action);
            }
            actions.remove(apps::ADD);
            actions.remove(apps::REMOVE);
        }
        if !self.api.supports_batch() || found.kind() != 3 {
            actions.remove(conversion::ACTION);
        }
        if discovered && !matches!(found.state, 2 | 6) && kind == "space" {
            actions.insert("requestJoin");
        }
        if joined
            && (kind == "groupDirectMessage"
                || kind == "space" && self.may_leave(group, id, viewer).await.unwrap_or(false))
        {
            actions.insert("leave");
        }
        let (access, settings) = if kind == "space" {
            let (access, settings) = mapping::settings(&found, &caps, &mut actions);
            (access, Some(settings))
        } else {
            ("unknown", None)
        };
        Ok(GroupView {
            group: found,
            conversation,
            caps,
            actions,
            access,
            settings,
        })
    }
}

fn encode_cursor(runtime: &str, key: &str, token: &str) -> Result<String, OperationFailure> {
    let cursor = Cursor {
        runtime: runtime.into(),
        key: key.into(),
        token: token.into(),
    };
    let bytes = serde_json::to_vec(&cursor).map_err(|_| provider_failure())?;
    let encoded = URL_SAFE_NO_PAD.encode(bytes);
    (encoded.len() <= MAX_CURSOR_BYTES)
        .then_some(encoded)
        .ok_or_else(wire::decoding)
}

struct Page {
    value: Value,
    profiles: Vec<Value>,
}

impl Page {
    fn member_ids(&self) -> impl Iterator<Item = &str> {
        self.value["conversation"]["members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(
                self.profiles
                    .iter()
                    .filter_map(|member| member["id"].as_str()),
            )
    }
}

fn affects(
    event: &Value,
    conversation: &str,
    baseline: Option<&Value>,
    members: &BTreeSet<String>,
) -> bool {
    let in_scope = |id: &Value| id.as_str().is_some_and(|id| equivalent(id, conversation));
    let has_member = |id: &Value| {
        id.as_str()
            .is_some_and(|id| members.contains(&identity(id)))
    };
    let changed_members = || {
        event["members"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| has_member(&row["id"])))
    };
    match event["type"].as_str() {
        Some("conversationUpdated" | "conversationClassified") => {
            in_scope(&event["conversation"]["id"])
        }
        Some("messageUpdated") => in_scope(&event["message"]["conversationID"]),
        Some("messageDeleted" | "conversationRemoved") => in_scope(&event["conversationID"]),
        Some("membersChanged") => in_scope(&event["conversationID"]) || changed_members(),
        Some("membersResolved") => changed_members(),
        Some("selfIdentified") => has_member(&event["member"]["id"]),
        Some("historyInvalidated") => event["conversationIDs"]
            .as_array()
            .is_none_or(|ids| ids.iter().any(in_scope)),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || in_scope(&event["scope"]["conversationID"])
        }
        Some("conversationsChanged") => {
            let updated = event["conversations"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| in_scope(&row["id"])));
            match (baseline, updated) {
                (Some(before), Some(after)) => {
                    ["kind", "members", "title", "avatarURL", "memberCount"]
                        .into_iter()
                        .any(|key| before[key] != after[key])
                }
                (None, None) => false,
                _ => true,
            }
        }
        _ => false,
    }
}

fn scope_retired(event: &Value, id: &str) -> bool {
    let in_scope = |value: &Value| value.as_str().is_some_and(|value| equivalent(value, id));
    match event["type"].as_str() {
        Some("conversationRemoved") => in_scope(&event["conversationID"]),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || in_scope(&event["scope"]["conversationID"])
        }
        _ => false,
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

fn decode_cursor(
    value: &Value,
    runtime: &str,
    key: &str,
) -> Result<Option<String>, OperationFailure> {
    if value.is_null() {
        return Ok(None);
    }
    let encoded = value
        .as_str()
        .filter(|value| value.len() <= MAX_CURSOR_BYTES)
        .ok_or_else(invalid)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
    let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.runtime != runtime || cursor.key != key || !valid_token(&cursor.token) {
        return Err(invalid());
    }
    Ok(Some(cursor.token))
}

fn valid_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TOKEN_BYTES && !value.chars().any(char::is_control)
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
