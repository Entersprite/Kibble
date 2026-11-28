use super::{conversation_id, micros};
use crate::{
    pblite::{Fields, Value},
    service_wire::encode_deadline,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value as Json, json};
use std::{format, string::String, vec::Vec};

pub(super) fn typing(event: Fields<'_, '_>) -> Option<Json> {
    let state = event.integer_in(1, 0..=2)?;
    if state == 0 {
        return None;
    }
    let member = event.nested(2)?.text(1).filter(|id| !id.is_empty())?;
    let (variant, context) = event.nested(3)?.oneof(&[1, 2])?;
    let mut update = if variant == 1 {
        json!({"conversationID": conversation_id(&context)?})
    } else {
        let (conversation, thread) = topic_address(&context)?;
        json!({"conversationID": conversation, "threadID": thread})
    };
    update["member"] = json!(member);
    update["isTyping"] = json!(state == 1);
    if let Some(version) = event.integer(4) {
        update["version"] = json!(version);
    }
    Some(json!({"type":"scopedTypingChanged", "activity":update}))
}

pub(super) fn receipts(event: Fields<'_, '_>) -> Option<Json> {
    let conversation = conversation_id(&event.nested(1)?)?;
    let set = event.nested(2)?;
    Some(receipt_fact(&conversation, set))
}

pub(super) fn receipt_fact(conversation: &str, set: Fields<'_, '_>) -> Json {
    let positions: Vec<_> = set
        .repeated(2)
        .iter()
        .filter_map(|receipt| {
            let member = receipt
                .nested(3)?
                .nested(1)?
                .text(1)
                .filter(|id| !id.is_empty())?;
            let position = receipt.integer(2).filter(|time| *time > 0)?;
            let time = DateTime::<Utc>::from_timestamp_micros(position)?
                .to_rfc3339_opts(SecondsFormat::Micros, true);
            Some(json!({"member":member,"readThrough":time}))
        })
        .collect();
    let mut activity = json!({"conversationID":conversation, "positions":positions});
    if let Some(enabled) = set.boolean(1) {
        activity["enabled"] = json!(enabled);
    }
    json!({"type":"readReceiptsChanged", "activity":activity})
}

pub(super) fn topic_viewed(event: Fields<'_, '_>) -> Option<Json> {
    let time = event.integer(2).filter(|time| *time > 0)?;
    thread_change(&event, json!({"type":"read", "upTo":micros(time)?}))
}

pub(super) fn topic_muted(event: Fields<'_, '_>) -> Option<Json> {
    let muted = event.boolean(2)?;
    thread_change(&event, json!({"type":"followed", "followed":!muted}))
}

pub(super) fn topic_metadata(event: Fields<'_, '_>) -> Option<Json> {
    let range = i64::from(i32::MIN)..=i64::from(i32::MAX);
    let replies = event.integer_in(2, range.clone())?;
    let mut change = json!({"type":"counted", "messages":replies + 1});
    if let Some(unread) = event.integer_in(3, range).filter(|count| *count > 0) {
        change["unread"] = json!(unread);
    }
    thread_change(&event, change)
}

fn thread_change(event: &Fields<'_, '_>, change: Json) -> Option<Json> {
    let (conversation, thread) = topic_address(&event.nested(1)?)?;
    Some(thread_fact(&conversation, thread, change))
}

pub(super) fn thread_fact(conversation: &str, thread: &str, change: Json) -> Json {
    json!({
        "type":"threadChanged", "conversationID":conversation, "threadID":thread, "change":change
    })
}

pub(super) fn topic_address<'p>(topic: &Fields<'p, '_>) -> Option<(String, &'p str)> {
    let conversation = conversation_id(&topic.nested(3)?)?;
    Some((conversation, topic.text(2).filter(|id| !id.is_empty())?))
}

pub(super) fn notifications(event: Fields<'_, '_>, now: DateTime<Utc>) -> Option<Json> {
    let conversation = conversation_id(&event.nested(1)?)?;
    let settings = event.nested(2)?;
    notification_values(&settings, now)?.event(&conversation)
}

#[derive(Default)]
pub(super) struct NotificationValues {
    pub level: Option<String>,
    pub muted: Option<bool>,
    pub expiry: Option<String>,
}

impl NotificationValues {
    pub(super) fn event(self, conversation: &str) -> Option<Json> {
        if self.level.is_none() && self.muted.is_none() {
            return None;
        }
        let mut event =
            json!({"type":"conversationNotificationSettingsChanged","conversationID":conversation});
        if let Some(level) = self.level {
            event["notificationLevel"] = json!(level);
        }
        if let Some(muted) = self.muted {
            event["muted"] = json!(muted);
        }
        if let Some(expiry) = self.expiry {
            event["muteUntil"] = json!(expiry);
        }
        Some(event)
    }
}

pub(super) fn notification_level(value: u64) -> String {
    match value {
        2 => "less".into(),
        3 => "never".into(),
        4 => "always".into(),
        5 => "lessWithNewThreads".into(),
        value => format!("provider:{value}"),
    }
}

pub(super) fn notification_values(
    settings: &Fields<'_, '_>,
    now: DateTime<Utc>,
) -> Option<NotificationValues> {
    let level = settings
        .integer_in(2, 0..=5)
        .map(|value| notification_level(value as u64));
    let mut muted = None;
    let mut expiry = None;
    if let Some(mute) = settings.nested(3) {
        match mute.integer_in(1, 0..=2) {
            Some(1) => muted = Some(false),
            Some(2) => {
                let until = mute.nested(2).and_then(|timestamp| {
                    let seconds = timestamp.integer(1).unwrap_or_default();
                    let nanos = timestamp
                        .integer_in(2, i64::from(i32::MIN)..=i64::from(i32::MAX))
                        .unwrap_or_default();
                    if !(0..1_000_000_000).contains(&nanos) {
                        return None;
                    }
                    DateTime::<Utc>::from_timestamp(seconds, nanos.try_into().ok()?)
                        .filter(|date| date.timestamp() > 0 || (date.timestamp() == 0 && nanos > 0))
                });
                muted = Some(until.is_none_or(|until| now < until));
                expiry = until
                    .filter(|until| now < *until)
                    .map(encode_deadline)
                    .transpose()
                    .ok()?;
            }
            _ => {}
        }
    }
    Some(NotificationValues {
        level,
        muted,
        expiry,
    })
}

pub(super) fn conversation_action(body: &Value<'_>, tag: i64) -> Option<Json> {
    let field = match tag {
        16 => 15,
        32 => 29,
        37 => 32,
        _ => return None,
    };
    let payload = body.positional_field(field)?;
    let group = payload.positional_field(1)?;
    let conversation = conversation_id(&Fields::new(group))?;
    let time = || payload.positional_field(2)?.integer();
    let enabled = |field| {
        payload
            .positional_field(field)
            .is_some_and(|value| matches!(value, Value::Bool(true)) || value.number() == Some(1))
    };
    match tag {
        16 if enabled(2) => Some(json!({
            "type":"conversationRemoved", "conversationID":conversation
        })),
        32 if enabled(3) => Some(json!({
            "type":"conversationRemoved", "conversationID":conversation,
            "historyBefore":micros(time().filter(|value| *value > 0)?)?
        })),
        37 => {
            let mut event =
                json!({"type":"conversationUnreadMarkChanged", "conversationID":conversation});
            let time = time()?;
            if time > 0 {
                event["at"] = json!(micros(time)?);
            }
            Some(event)
        }
        _ => None,
    }
}
