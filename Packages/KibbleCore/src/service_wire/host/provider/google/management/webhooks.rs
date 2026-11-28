use super::super::{
    labels::{Requests, failure},
    proto,
    web_url::https_avatar,
};
use super::{
    GroupView, Page, invalid,
    web::{self, WebGroup},
    wire::decoding,
};
use crate::{
    channel_http::CookieStore,
    pblite::{Fields, Value as Pb},
    service::Failure,
    service_wire::{OperationFailure, host::refusal},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use reqwest::Url;
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, vec::Vec};

pub(super) const ACTIONS: [&str; 3] = ["createWebhook", "editWebhook", "deleteWebhook"];
const LIST: &str = "yVxlUd";
const CREATE: &str = "yljFfb";
const UPDATE: &str = "W7SEjd";
const DELETE: &str = "ITXKid";
const MAX_TOKEN: usize = 4096;
const MAX_ROWS: usize = 512;

pub(super) enum Change {
    Save {
        token: Option<String>,
        name: String,
        avatar: String,
    },
    Delete(String),
}

impl Change {
    pub fn decode(action: &str, value: &Value) -> Result<Self, OperationFailure> {
        let token = || {
            value["webhookID"]
                .as_str()
                .filter(|token| (1..=MAX_TOKEN).contains(&token.len()))
                .map(String::from)
                .ok_or_else(invalid)
        };
        if action == "deleteWebhook" {
            return Ok(Self::Delete(token()?));
        }
        let name = value["name"].as_str().ok_or_else(invalid)?;
        let avatar = value["avatarURL"].as_str().ok_or_else(invalid)?;
        if name.trim().is_empty()
            || name.encode_utf16().count() > 25
            || long_whitespace(name)
            || avatar.encode_utf16().count() > 1000
            || (!avatar.is_empty() && https_avatar(avatar).is_none())
        {
            return Err(invalid());
        }
        Ok(Self::Save {
            token: (action == "editWebhook").then(token).transpose()?,
            name: name.into(),
            avatar: avatar.into(),
        })
    }

    pub fn action(&self) -> &'static str {
        match self {
            Self::Save { token: None, .. } => "createWebhook",
            Self::Save { token: Some(_), .. } => "editWebhook",
            Self::Delete(_) => "deleteWebhook",
        }
    }

    pub async fn prepare(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        id: &str,
    ) -> Result<Write, OperationFailure> {
        let group = WebGroup::new(id)?;
        match self {
            Self::Save {
                token,
                name,
                avatar,
            } => {
                let (rpc, target, raw) = if let Some(token) = token {
                    let raw = existing(requests, &group, token).await?;
                    (UPDATE, json!([group.payload(), raw]), Some(raw))
                } else {
                    (CREATE, group.payload(), None)
                };
                Ok(Write {
                    rpc,
                    payload: json!([target, name, avatar, null, avatar]),
                    confirms: Confirmation::Save {
                        raw,
                        name: name.clone(),
                        avatar: avatar.clone(),
                    },
                })
            }
            Self::Delete(token) => {
                let raw = existing(requests, &group, token).await?;
                Ok(Write {
                    rpc: DELETE,
                    payload: json!([[group.payload(), raw]]),
                    confirms: Confirmation::Delete(raw),
                })
            }
        }
    }
}

pub(super) struct Write {
    rpc: &'static str,
    payload: Value,
    confirms: Confirmation,
}

enum Confirmation {
    Save {
        raw: Option<String>,
        name: String,
        avatar: String,
    },
    Delete(String),
}

impl Write {
    pub async fn send(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        id: &str,
    ) -> Result<(), OperationFailure> {
        let group = WebGroup::new(id)?;
        let answer = web::call(requests, self.rpc, self.payload.clone()).await?;
        let confirmed = match &self.confirms {
            Confirmation::Save { raw, name, avatar } => {
                let bytes = serde_json::to_vec(&answer).map_err(|_| decoding())?;
                let reply = Pb::parse(&bytes).map_err(|_| decoding())?;
                let reply = nested(&Fields::new(&reply), 1)?;
                let row = Row::decode(&reply, &group)?;
                raw.as_ref().is_none_or(|id| *id == row.id)
                    && row.name == *name
                    && row.avatar.as_ref() == Some(avatar)
            }
            Confirmation::Delete(raw) => !rows(requests, &group)
                .await?
                .iter()
                .any(|row| row.id == *raw),
        };
        if confirmed {
            Ok(())
        } else {
            Err(failure("operationUnknown"))
        }
    }
}

pub(super) async fn integrations(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    id: &str,
    view: &GroupView,
) -> Result<Page, OperationFailure> {
    if view.group.state != 2 {
        return Err(unsupported());
    }
    let group = WebGroup::new(id)?;
    let allowed: Vec<_> = ["editWebhook", "deleteWebhook"]
        .into_iter()
        .filter(|action| view.actions.contains(action))
        .collect();
    let mut hooks = Vec::new();
    let mut profiles = Vec::new();
    for row in rows(requests, &group).await? {
        let id = encode(&group, &row.id)?;
        let avatar = row
            .avatar
            .as_deref()
            .filter(|avatar| row.delivery.as_deref() != Some(*avatar))
            .and_then(https_avatar);
        hooks.push(json!({"id":id,"name":row.name,"avatarURL":avatar,"allowedActions":allowed}));
        if avatar.is_some() {
            profiles.push(json!({"id":id,"avatarURL":avatar}));
        }
    }
    Ok(Page {
        value: json!({
            "apps":[], "canAddApps":false, "webhooks":hooks,
            "canCreateWebhook":view.actions.contains("createWebhook")
        }),
        profiles,
    })
}

pub(super) async fn delivery(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    id: &str,
    raw: &str,
    view: &GroupView,
) -> Result<Value, OperationFailure> {
    if view.group.state != 2 || !ACTIONS.iter().any(|action| view.actions.contains(action)) {
        return Err(unsupported());
    }
    let delivery = rows(requests, &WebGroup::new(id)?)
        .await?
        .into_iter()
        .find(|row| row.id == raw)
        .and_then(|row| row.delivery)
        .filter(|url| valid_delivery(url))
        .ok_or_else(decoding)?;
    Ok(json!(delivery))
}

async fn existing(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &WebGroup<'_>,
    token: &str,
) -> Result<String, OperationFailure> {
    let raw = reference(token, group)?;
    if rows(requests, group).await?.iter().any(|row| row.id == raw) {
        Ok(raw)
    } else {
        Err(unsupported())
    }
}

pub(super) fn reference(token: &str, group: &WebGroup<'_>) -> Result<String, OperationFailure> {
    if !(1..=MAX_TOKEN).contains(&token.len()) {
        return Err(invalid());
    }
    let bytes = STANDARD.decode(token).map_err(|_| invalid())?;
    let value = proto::decode("WebhookReference", &bytes).map_err(|_| invalid())?;
    let raw = match value.get_field_by_number(2).as_deref() {
        Some(Wire::String(raw)) if !raw.is_empty() => raw.clone(),
        _ => return Err(invalid()),
    };
    if value != reference_proto(group, &raw) {
        return Err(refusal(Failure::NotAuthorized));
    }
    Ok(raw)
}

fn encode(group: &WebGroup<'_>, raw: &str) -> Result<String, OperationFailure> {
    let token = STANDARD.encode(reference_proto(group, raw).encode_to_vec());
    (token.len() <= MAX_TOKEN)
        .then_some(token)
        .ok_or_else(decoding)
}

fn reference_proto(group: &WebGroup<'_>, raw: &str) -> DynamicMessage {
    proto::build(
        "WebhookReference",
        [
            (1, Wire::Message(group.proto())),
            (2, Wire::String(raw.into())),
        ],
    )
}

async fn rows(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &WebGroup<'_>,
) -> Result<Vec<Row>, OperationFailure> {
    let answer = web::call(requests, LIST, json!([group.payload()])).await?;
    let bytes = serde_json::to_vec(&answer).map_err(|_| decoding())?;
    let answer = Pb::parse(&bytes).map_err(|_| decoding())?;
    let fields = Fields::new(&answer);
    let list = single(&fields, 1)?
        .map(|value| value.array().ok_or_else(decoding))
        .transpose()?;
    let list = list.unwrap_or_default();
    if list.len() > MAX_ROWS {
        return Err(decoding());
    }
    let mut ids = BTreeSet::new();
    list.iter()
        .map(|value| {
            let row = Row::decode(&Fields::new(value), group)?;
            if !ids.insert(row.id.clone()) {
                return Err(decoding());
            }
            Ok(row)
        })
        .collect()
}

struct Row {
    id: String,
    name: String,
    avatar: Option<String>,
    delivery: Option<String>,
}

impl Row {
    fn decode(fields: &Fields<'_, '_>, group: &WebGroup<'_>) -> Result<Self, OperationFailure> {
        let id = nested(fields, 1)?;
        let address = nested(&id, 1)?;
        if !group.matches(&address) {
            return Err(decoding());
        }
        let id = text(&id, 2)?
            .filter(|id| (1..=MAX_TOKEN).contains(&id.len()))
            .ok_or_else(decoding)?;
        text(fields, 2)?; // Validate the known token field without retaining it.
        Ok(Self {
            id: id.into(),
            name: text(fields, 6)?.unwrap_or_default().into(),
            avatar: text(fields, 10)?.map(String::from),
            delivery: text(fields, 3)?.map(String::from),
        })
    }
}

fn single<'p, 'a>(
    fields: &Fields<'p, 'a>,
    number: usize,
) -> Result<Option<&'p Pb<'a>>, OperationFailure> {
    let mut values = fields.values(number);
    let value = values.next();
    if values.next().is_some() {
        Err(decoding())
    } else {
        Ok(value)
    }
}

fn nested<'p, 'a>(
    fields: &Fields<'p, 'a>,
    number: usize,
) -> Result<Fields<'p, 'a>, OperationFailure> {
    let value = single(fields, number)?
        .filter(|value| value.array().is_some())
        .ok_or_else(decoding)?;
    Ok(Fields::new(value))
}

fn text<'p>(fields: &Fields<'p, '_>, number: usize) -> Result<Option<&'p str>, OperationFailure> {
    single(fields, number)?
        .map(|value| value.text().ok_or_else(decoding))
        .transpose()
}

fn long_whitespace(value: &str) -> bool {
    let mut run = 0;
    value.chars().any(|unit| {
        run = if unit.is_whitespace() { run + 1 } else { 0 };
        run >= 6
    })
}

fn valid_delivery(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.contains('@')
        && !raw.chars().any(char::is_control)
        && Url::parse(raw).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
}

fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}
