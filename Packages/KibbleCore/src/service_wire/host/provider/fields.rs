use crate::service_wire::{encode, parse_deadline};
use crate::storage::{Conversation, ConversationWrite, Error, Member, Storage};
use serde_json::{Map, Value};
use std::{string::String, vec::Vec};

#[derive(Clone, Copy)]
pub(super) struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    pub fn new(value: &'a Value) -> Result<Self, Error> {
        value.as_object().map(Self).ok_or(Error::Codec)
    }

    pub fn value(self, key: &str) -> Option<&'a Value> {
        self.0.get(key).filter(|value| !value.is_null())
    }

    pub fn object(self, key: &str) -> Result<Self, Error> {
        Self::new(self.value(key).ok_or(Error::Codec)?)
    }

    pub fn text(self, key: &str) -> Result<&'a str, Error> {
        self.optional_text(key)?.ok_or(Error::Codec)
    }

    pub fn optional_text(self, key: &str) -> Result<Option<&'a str>, Error> {
        self.value(key)
            .map(|value| value.as_str().ok_or(Error::Codec))
            .transpose()
    }

    pub fn boolean(self, key: &str) -> Result<Option<bool>, Error> {
        self.value(key)
            .map(|value| value.as_bool().ok_or(Error::Codec))
            .transpose()
    }

    pub fn integer(self, key: &str) -> Result<Option<i64>, Error> {
        self.value(key)
            .map(|value| value.as_i64().ok_or(Error::Codec))
            .transpose()
    }

    pub fn time(self, key: &str) -> Result<Option<f64>, Error> {
        self.optional_text(key)?
            .map(|wire| {
                let date = parse_deadline(wire).map_err(|_| Error::Codec)?;
                Ok(date.timestamp() as f64 + f64::from(date.timestamp_subsec_nanos()) / 1e9)
            })
            .transpose()
    }

    pub fn array(self, key: &str) -> Result<&'a [Value], Error> {
        self.value(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or(Error::Codec)
    }

    pub fn json(self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.value(key)
            .map(|value| {
                Self::new(value)?;
                encode(value).map_err(|_| Error::Codec)
            })
            .transpose()
    }
}

pub(super) fn texts(
    values: &[Value],
) -> impl ExactSizeIterator<Item = Result<&[u8], Error>> + Clone {
    values
        .iter()
        .map(|value| value.as_str().map(str::as_bytes).ok_or(Error::Codec))
}

pub(super) fn equivalent(a: &[u8], b: &[u8]) -> bool {
    match (core::str::from_utf8(a), core::str::from_utf8(b)) {
        (Ok(a), Ok(b)) => super::super::records::equivalent(a, b),
        _ => a == b,
    }
}

pub(super) fn write_conversation(
    storage: &mut Storage<'_>,
    fields: Fields<'_>,
    mode: ConversationWrite,
) -> Result<(), Error> {
    let meeting = fields.json("meeting")?;
    let members = fields
        .value("members")
        .map_or(Ok(&[][..]), |_| fields.array("members"))?;
    let conversation = Conversation {
        id: fields.text("id")?.as_bytes(),
        kind: fields.text("kind")?.as_bytes(),
        title: fields.optional_text("title")?.map(str::as_bytes),
        avatar: fields.optional_text("avatarURL")?.map(str::as_bytes),
        last_activity: fields.time("lastActivity")?,
        unread_count: fields.integer("unreadCount")?.unwrap_or(0),
        has_unread: fields.boolean("hasUnread")?.unwrap_or(false),
        muted: fields.boolean("isMuted")?.unwrap_or(false),
        mute_until: fields.time("notificationMuteUntil")?,
        notification_level: fields
            .optional_text("notificationLevel")?
            .unwrap_or("always")
            .as_bytes(),
        threaded: fields.boolean("isThreaded")?.unwrap_or(false),
        member_count: fields.integer("memberCount")?,
        replies_enabled: fields.boolean("repliesEnabled")?.unwrap_or(false),
        has_unread_thread: fields.boolean("hasUnreadThread")?.unwrap_or(false),
        last_read: fields.time("readPosition")?,
        marked_unread: fields.time("markedUnreadAt")?,
        cleared_before: fields.time("historyClearedBefore")?,
        latest_root: fields.time("latestMainMessageAt")?,
        meeting: meeting.as_deref(),
    };
    storage.write_conversation(conversation, mode, texts(members), equivalent)
}

pub(super) fn upsert_member(storage: &mut Storage<'_>, fields: Fields<'_>) -> Result<(), Error> {
    let status = fields.json("status")?;
    let calendar = fields.json("calendar")?;
    storage.upsert_member(&Member {
        id: fields.text("id")?.as_bytes(),
        kind: fields.text("kind")?.as_bytes(),
        name: fields.optional_text("displayName")?.map(str::as_bytes),
        email: fields.optional_text("email")?.map(str::as_bytes),
        avatar: fields.optional_text("avatarURL")?.map(str::as_bytes),
        presence: fields.optional_text("presence")?.map(str::as_bytes),
        dnd_until: fields.time("doNotDisturbUntil")?,
        status: status.as_deref(),
        calendar: calendar.as_deref(),
    })
}
