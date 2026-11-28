mod permissions;

use super::super::super::{
    conversation_id,
    labels::{Requests, failure},
    proto,
    recovery::build_header,
};
use super::super::wire::{Group, decoding};
use super::{Edit, GroupView};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{OperationFailure, host::records::equivalent},
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{string::String, vec, vec::Vec};
use unicode_segmentation::UnicodeSegmentation;

pub(super) enum Patch {
    Details(&'static str, DetailsPatch),
    Permissions(permissions::Patch),
}

#[derive(Default)]
pub(super) struct DetailsPatch {
    name: Option<String>,
    description: Option<String>,
    guidelines: Option<String>,
    emoji: Option<String>,
}

impl Patch {
    pub fn decode(tag: &str, value: &Value) -> Result<Option<Self>, OperationFailure> {
        let details = match tag {
            "identity" if !value["access"].is_null() => return Err(unsupported()),
            "identity" => Self::Details(
                "identity",
                DetailsPatch {
                    name: optional_text(value, "name")?,
                    description: optional_text(value, "description")?,
                    ..DetailsPatch::default()
                },
            ),
            "details" => {
                let value = &value["details"];
                if !value.is_object() {
                    return Err(invalid());
                }
                Self::Details(
                    "details",
                    DetailsPatch {
                        name: optional_text(value, "name")?,
                        description: optional_text(value, "description")?,
                        guidelines: optional_text(value, "guidelines")?,
                        emoji: optional_text(value, "emoji")?,
                    },
                )
            }
            "guidelines" => Self::Details(
                "guidelines",
                DetailsPatch {
                    guidelines: Some(required_text(value, "guidelines")?),
                    ..DetailsPatch::default()
                },
            ),
            "emoji" => Self::Details(
                "emoji",
                DetailsPatch {
                    emoji: Some(required_text(value, "emoji")?),
                    ..DetailsPatch::default()
                },
            ),
            "settings" => Self::Permissions(permissions::Patch::decode(&value["settings"])?),
            _ => return Ok(None),
        };
        Ok(Some(details))
    }

    pub fn action(&self) -> &'static str {
        match self {
            Self::Details(action, _) => action,
            Self::Permissions(_) => "settings",
        }
    }

    pub async fn prepare(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        edit: &Edit,
        before: &GroupView,
    ) -> Result<Update, OperationFailure> {
        if let Self::Details(_, patch) = self {
            patch.authorize(before)?;
        }
        let fresh;
        let original = match self {
            Self::Details("identity", patch) if patch.description.is_none() => &before.group,
            _ => {
                fresh = edit.fresh_joined_group(requests, before).await?;
                &fresh
            }
        };
        let request = match self {
            Self::Details(_, patch) => patch.request(&edit.group, original)?,
            Self::Permissions(patch) => patch.request(&edit.group, original, before)?,
        };
        Ok(Update { request })
    }
}

impl DetailsPatch {
    fn authorize(&self, before: &GroupView) -> Result<(), OperationFailure> {
        let space = before.conversation["kind"] == "space";
        if before.group.state != 2 {
            return Err(not_authorized());
        }
        if self.name.is_none()
            && self.description.is_none()
            && self.guidelines.is_none()
            && self.emoji.is_none()
        {
            return Err(unsupported());
        }
        for (value, grant, scope) in [
            (&self.name, "rename", true),
            (&self.description, "description", true),
            (&self.guidelines, "guidelines", space),
            (&self.emoji, "emoji", space),
        ] {
            if value.is_some() && (!scope || !before.actions.contains(grant)) {
                return Err(not_authorized());
            }
        }
        if self.name.as_deref().is_some_and(|name| {
            name.encode_utf16().count() > 128 || space && name.trim().is_empty()
        }) || self
            .description
            .as_deref()
            .is_some_and(|text| text.encode_utf16().count() > 150)
            || self
                .guidelines
                .as_deref()
                .is_some_and(|text| text.encode_utf16().count() > 5000)
            || self
                .emoji
                .as_deref()
                .is_some_and(|emoji| emoji.graphemes(true).nth(1).is_some())
        {
            return Err(provider_problem(
                "A conversation detail exceeds its character limit or is empty.",
            ));
        }
        Ok(())
    }

    fn request(
        &self,
        group: &DynamicMessage,
        original: &Group,
    ) -> Result<DynamicMessage, OperationFailure> {
        let mut fields = vec![
            (11, Wire::Message(group.clone())),
            (100, Wire::Message(build_header())),
        ];
        let mut masks = Vec::new();
        if let Some(name) = &self.name {
            fields.push((2, Wire::String(name.clone())));
            masks.push(Wire::EnumNumber(1));
        }
        if self.description.is_some() || self.guidelines.is_some() {
            let mut details = original.group_message(37, "GroupDetails")?;
            if let Some(description) = &self.description {
                details.set_field_by_number(1, Wire::String(description.clone()));
            }
            if let Some(guidelines) = &self.guidelines {
                details.set_field_by_number(2, Wire::String(guidelines.clone()));
            }
            fields.push((7, Wire::Message(details)));
            masks.push(Wire::EnumNumber(4));
        }
        if let Some(value) = &self.emoji {
            let mut avatar = original.group_message(30, "SpaceAvatar")?;
            let emoji = proto::build("Emoji", [(1, Wire::String(value.clone()))]);
            avatar.set_field_by_number(1, Wire::Message(emoji));
            fields.push((6, Wire::Message(avatar)));
            masks.push(Wire::EnumNumber(3));
        }
        fields.push((4, Wire::List(masks)));
        Ok(proto::build("UpdateGroupRequest", fields))
    }
}

pub(super) struct Update {
    request: DynamicMessage,
}

impl Update {
    pub async fn send(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        edit: &Edit,
    ) -> Result<(), OperationFailure> {
        let response = requests
            .call(
                "update_group",
                "UpdateGroupResponse",
                self.request.clone(),
                true,
            )
            .await?;
        let typed = proto::fields(response).map_err(|_| decoding())?;
        let response = Fields::new(&typed);
        if response
            .nested(1)
            .and_then(|group| group.nested(1))
            .is_some_and(|id| !conversation_id(&id).is_some_and(|id| equivalent(&id, &edit.id)))
        {
            return Err(unconfirmed());
        }
        Ok(())
    }

    pub fn confirm(&self, actual: &Group) -> Result<(), OperationFailure> {
        if actual.state != 2 {
            return Err(unconfirmed());
        }
        let fields = actual.fields();
        let expected = proto::fields(self.request.clone()).map_err(|_| decoding())?;
        let expected = Fields::new(&expected);
        if expected
            .text(2)
            .is_some_and(|title| fields.text(2).unwrap_or_default() != title)
        {
            return Err(unconfirmed());
        }
        if let Some(details) = expected.nested(7) {
            let current = fields.nested(37);
            for field in [1, 2] {
                let value = current
                    .as_ref()
                    .and_then(|current| current.text(field))
                    .unwrap_or_default();
                if value != details.text(field).unwrap_or_default() {
                    return Err(unconfirmed());
                }
            }
        }
        if let Some(emoji) = expected.nested(6).and_then(|avatar| avatar.nested(1)) {
            let value = fields
                .nested(30)
                .and_then(|avatar| avatar.nested(1))
                .and_then(|emoji| emoji.text(1))
                .unwrap_or_default();
            if value != emoji.text(1).unwrap_or_default() {
                return Err(unconfirmed());
            }
        }
        if let Some(Wire::Message(rules)) = self
            .request
            .get_field_by_number(8)
            .as_deref()
            .filter(|_| self.request.has_field_by_number(8))
        {
            let current = actual.group_message(48, "SpacePermissionSet")?;
            if !permissions::confirms(rules, &current) {
                return Err(unconfirmed());
            }
        }
        Ok(())
    }
}

fn optional_text(value: &Value, field: &str) -> Result<Option<String>, OperationFailure> {
    if value[field].is_null() {
        Ok(None)
    } else {
        required_text(value, field).map(Some)
    }
}

fn required_text(value: &Value, field: &str) -> Result<String, OperationFailure> {
    value[field].as_str().map(String::from).ok_or_else(invalid)
}

fn invalid() -> OperationFailure {
    failure("invalidRequest")
}

fn unsupported() -> OperationFailure {
    crate::service_wire::host::refusal(Failure::UnsupportedOperation)
}

fn not_authorized() -> OperationFailure {
    crate::service_wire::host::refusal(Failure::NotAuthorized)
}

fn unconfirmed() -> OperationFailure {
    failure("operationUnknown")
}

fn provider_problem(message: &str) -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(json!({"type":"unknown","message":message})),
    }
}
