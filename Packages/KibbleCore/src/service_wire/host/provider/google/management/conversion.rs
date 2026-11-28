use super::super::labels::{Requests, failure};
use super::{GroupView, web, wire::Group};
use crate::{
    channel_http::CookieStore,
    service::Failure,
    service_wire::{OperationFailure, host::refusal},
};
use serde_json::{Value, json};
use std::string::String;
use unicode_segmentation::UnicodeSegmentation;

pub(super) const ACTION: &str = "convertToSpace";
const RPC: &str = "JpvLpe";

pub(super) struct Conversion {
    name: String,
    emoji: Option<String>,
}

impl Conversion {
    pub fn decode(value: &Value) -> Result<Self, OperationFailure> {
        let name = value["name"].as_str().ok_or_else(super::invalid)?;
        let emoji = match &value["emoji"] {
            Value::Null => None,
            value => Some(value.as_str().ok_or_else(super::invalid)?),
        };
        if value["acknowledgingHistoryChange"] != true
            || name.trim().is_empty()
            || name.encode_utf16().count() > 128
            || emoji.is_some_and(|value| value.graphemes(true).nth(1).is_some())
        {
            return Err(unsupported());
        }
        Ok(Self {
            name: name.into(),
            emoji: emoji.map(String::from),
        })
    }

    pub fn payload(&self, id: &str, fresh: &Group) -> Result<Value, OperationFailure> {
        if fresh.kind() != 3 {
            return Err(unsupported());
        }
        let group = web::WebGroup::new(id)?.payload();
        let (avatar, masks) = self.emoji.as_ref().map_or_else(
            || (Value::Null, json!([1, 7])),
            |emoji| (json!([[emoji]]), json!([1, 7, 3])),
        );
        Ok(json!([
            group,
            self.name,
            null,
            null,
            null,
            avatar,
            masks,
            null,
            null,
            [[6, "SPACE"]]
        ]))
    }

    pub fn confirm(&self, actual: &Group) -> Result<(), OperationFailure> {
        let fields = actual.fields();
        let emoji = fields
            .nested(30)
            .and_then(|avatar| avatar.nested(1))
            .and_then(|emoji| emoji.text(1));
        if actual.state != 2
            || !matches!(actual.kind(), 4 | 5 | 7)
            || fields.text(2) != Some(self.name.as_str())
            || self
                .emoji
                .as_deref()
                .is_some_and(|value| emoji != Some(value))
        {
            return Err(unconfirmed());
        }
        Ok(())
    }
}

pub(super) async fn submit(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    payload: Value,
) -> Result<(), OperationFailure> {
    web::call(requests, RPC, payload).await?;
    Ok(())
}

pub(super) fn consequences(view: &GroupView) -> Result<Value, OperationFailure> {
    if !view.actions.contains(ACTION) {
        return Err(unsupported());
    }
    let mut items = std::vec![json!({
        "topic":{"type":"sameConversation"}, "outcome":{"type":"kept"}
    })];
    for topic in [
        "membership",
        "messages",
        "history",
        "invitations",
        "integrations",
        "externalPeople",
        "undo",
    ] {
        items.push(json!({"topic":{"type":topic},"outcome":{"type":"unknown"}}));
    }
    Ok(json!({"items":items,"requiresHistoryAcknowledgement":true}))
}

fn unconfirmed() -> OperationFailure {
    failure("operationUnknown")
}

fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}
