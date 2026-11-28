use super::super::encode_deadline;
use super::records::{equivalent, identity};
use crate::storage::{ColumnValue, Error, ProjectionQuery, ProjectionRow, Storage};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, string::String, vec, vec::Vec};

pub(super) fn has_conversation(storage: &Storage<'_>, id: &str) -> Result<bool, Error> {
    let mut visible = false;
    storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |_| {
        visible = true;
        Ok(())
    })?;
    Ok(visible)
}

pub(super) fn conversation_kind(storage: &Storage<'_>, id: &str) -> Result<Option<String>, Error> {
    let mut kind = None;
    storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |mut row| {
        row.visit(|name, value| {
            if name == b"kind" {
                kind = Some(String::from(text(value)?));
            }
            Ok(())
        })
    })?;
    Ok(kind)
}

#[cfg(feature = "service-runtime")]
pub(super) fn conversation_unread_mark(
    storage: &Storage<'_>,
    id: &str,
) -> Result<Option<String>, Error> {
    let mut mark = None;
    storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |mut row| {
        row.visit(|name, value| {
            if name == b"markedUnreadAt" && !matches!(value, ColumnValue::Null) {
                mark = Some(date(value)?);
            }
            Ok(())
        })
    })?;
    Ok(mark)
}

/// A detached cache omits transient state from the previous runtime.
/// An active provider reads the state it has actually committed.
pub(super) fn snapshot(
    storage: &Storage<'_>,
    active_provider: bool,
    selected: Option<&str>,
    snapshot_limit: usize,
) -> Result<Value, Error> {
    let mut members = Vec::new();
    storage.read_projection(ProjectionQuery::Members, |row| {
        members.push(member(row, active_provider)?);
        Ok(())
    })?;

    let conversations = conversations(storage)?;
    let selected = selected.and_then(|selected| {
        conversations.iter().find_map(|row| {
            row["id"]
                .as_str()
                .filter(|id| equivalent(id, selected))
                .map(String::from)
        })
    });

    let mut local = None;
    storage.read_projection(ProjectionQuery::LocalMember, |row| {
        visit(row, |_, value| {
            if !matches!(value, ColumnValue::Null) {
                let local_id = text(value)?;
                local = members
                    .iter()
                    .find(|member| {
                        member["id"]
                            .as_str()
                            .is_some_and(|id| equivalent(id, local_id))
                    })
                    .cloned();
            }
            Ok(())
        })
    })?;
    let mut connection = json!({"type": "idle"});
    if active_provider {
        storage.read_projection(ProjectionQuery::ConnectionState, |mut row| {
            row.visit(|_, column| {
                if !matches!(column, ColumnValue::Null) {
                    connection = object(column)?;
                }
                Ok(())
            })
        })?;
    }
    let mut events = vec![
        json!({"type": "conversationsChanged", "conversations": conversations}),
        json!({"type": "membersResolved", "members": members}),
        json!({"type": "connectionStateChanged", "state": connection}),
    ];
    if active_provider {
        storage.read_projection(ProjectionQuery::Availability, |mut row| {
            row.visit(|_, column| {
                events.push(json!({"type":"availabilityChanged","availability":object(column)?}));
                Ok(())
            })
        })?;
        events.extend(
            resource_statuses(storage)?
                .into_iter()
                .map(|status| json!({"type": "resourceSyncChanged", "syncStatus": status})),
        );
    }
    if let Some(member) = local {
        events.push(json!({"type": "selfIdentified", "member": member}));
    }
    if let Some(selected) = selected {
        let base = serde_json::to_vec(&events).map_err(|_| Error::Codec)?.len();
        let mut remaining = snapshot_limit.saturating_sub(base).min(2 * 1024 * 1024);
        let mut append = |event| -> Result<(), Error> {
            let bytes = serde_json::to_vec(&event).map_err(|_| Error::Codec)?.len() + 1;
            if let Some(left) = remaining.checked_sub(bytes) {
                remaining = left;
                events.push(event);
            }
            Ok(())
        };
        storage.read_projection(ProjectionQuery::Pins(selected.as_bytes()), |mut row| {
            row.visit(|_, cell| {
                append(json!({
                    "type":"messagePinsLoaded", "conversationID":selected, "pins":object(cell)?,
                }))
            })
        })?;
        append(history_event(
            &selected,
            recent_history(storage, &selected)?,
        ))?;
    }
    Ok(Value::Array(events))
}

pub(super) fn history_event(conversation: &str, rows: Vec<Value>) -> Value {
    json!({"type":"historyLoaded","history":{"conversationID":conversation,"messages":rows}})
}

pub(super) fn recent_history(
    storage: &Storage<'_>,
    conversation: &str,
) -> Result<Vec<Value>, Error> {
    let mut rows = Vec::new();
    storage.read_projection(
        ProjectionQuery::RecentHistory {
            conversation: conversation.as_bytes(),
            limit: 200,
        },
        |row| {
            rows.push(message(row)?);
            Ok(())
        },
    )?;
    rows.reverse();
    Ok(rows)
}

pub(super) fn message(row: ProjectionRow<'_>) -> Result<Value, Error> {
    message_with_time(row).map(|(message, _)| message)
}

pub(super) fn message_with_time(row: ProjectionRow<'_>) -> Result<(Value, Option<f64>), Error> {
    let mut fields = Map::new();
    let mut created_at = None;
    visit(row, |name, cell| {
        let value = match (name, cell) {
            (_, ColumnValue::Null) => return Ok(()),
            (
                b"id" | b"conversationID" | b"threadID" | b"sender" | b"text" | b"localID"
                | b"callStatus" | b"activity",
                cell,
            ) => text(cell)?.into(),
            (b"createdAt", cell) => {
                created_at = Some(unix_seconds(&cell)?);
                date(cell)?.into()
            }
            (b"editedAt", cell) => date(cell)?.into(),
            (b"isDeleted", ColumnValue::Integer(value)) => (value != 0).into(),
            (b"isReply", ColumnValue::Integer(value)) if value != 0 => true.into(),
            (b"callMetadata" | b"content", cell) => object(cell)?,
            (b"reactions" | b"attachments" | b"mentions" | b"links" | b"cards", cell) => {
                let rows: Vec<Value> =
                    serde_json::from_str(text(cell)?).map_err(|_| Error::Codec)?;
                if rows.is_empty() && matches!(name, b"mentions" | b"links" | b"cards") {
                    return Ok(());
                }
                Value::Array(rows)
            }
            _ => return Ok(()),
        };
        fields.insert(column_name(name)?.into(), value);
        Ok(())
    })?;
    Ok((Value::Object(fields), created_at))
}

pub(super) fn resource_statuses(storage: &Storage<'_>) -> Result<Vec<Value>, Error> {
    let mut statuses = Vec::new();
    storage.read_projection(ProjectionQuery::ResourceStatuses, |mut row| {
        row.visit(|_, column| {
            statuses.push(object(column)?);
            Ok(())
        })
    })?;
    Ok(statuses)
}

pub(super) fn conversations(storage: &Storage<'_>) -> Result<Vec<Value>, Error> {
    let mut membership: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    storage.read_projection(ProjectionQuery::Membership(None), |row| {
        let mut conversation = None;
        let mut member = None;
        visit(row, |name, value| {
            match name {
                b"conversationID" => conversation = Some(identity(text(value)?)),
                b"memberID" => member = Some(Value::from(text(value)?)),
                _ => {}
            }
            Ok(())
        })?;
        membership
            .entry(conversation.ok_or(Error::Codec)?)
            .or_default()
            .push(member.ok_or(Error::Codec)?);
        Ok(())
    })?;
    let mut conversations = Vec::new();
    storage.read_projection(ProjectionQuery::Conversations, |row| {
        let mut conversation = conversation(row)?;
        let id = conversation
            .get("id")
            .and_then(Value::as_str)
            .ok_or(Error::Codec)?;
        let ids = membership.get(&identity(id)).cloned().unwrap_or_default();
        conversation.insert("members".into(), Value::Array(ids));
        conversations.push(Value::Object(conversation));
        Ok(())
    })?;
    Ok(conversations)
}

pub(super) fn conversation_row(storage: &Storage<'_>, id: &str) -> Result<Option<Value>, Error> {
    let mut result = None;
    storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |row| {
        result = Some(conversation(row)?);
        Ok(())
    })?;
    let Some(mut result) = result else {
        return Ok(None);
    };
    let mut members = Vec::new();
    storage.read_projection(ProjectionQuery::Membership(Some(id.as_bytes())), |row| {
        visit(row, |name, value| {
            if name == b"memberID" {
                members.push(Value::from(text(value)?));
            }
            Ok(())
        })
    })?;
    result.insert("members".into(), Value::Array(members));
    Ok(Some(Value::Object(result)))
}

#[cfg(feature = "service-runtime")]
pub(super) fn conversation_history_cutoff(
    storage: &Storage<'_>,
    id: &str,
) -> Result<Option<String>, Error> {
    storage
        .conversation_history_cutoff(id.as_bytes())?
        .map(|at| date(ColumnValue::Real(at)))
        .transpose()
}

#[cfg(feature = "provider-http")]
pub(super) fn account_member(storage: &Storage<'_>, id: &str) -> Result<Option<Value>, Error> {
    let mut result = None;
    storage.read_projection(
        ProjectionQuery::NotificationMembers(&[id.as_bytes()]),
        |row| {
            result = Some(member(row, true)?);
            Ok(())
        },
    )?;
    Ok(result)
}

#[cfg(feature = "service-runtime")]
#[derive(Default)]
pub(super) struct PresenceMember {
    pub id: String,
    pub directory: bool,
    pub presence: Option<String>,
    pub do_not_disturb_until: Option<DateTime<Utc>>,
    pub status: Option<Value>,
}

#[cfg(feature = "service-runtime")]
pub(super) fn presence_members(
    storage: &Storage<'_>,
    mut apply: impl FnMut(PresenceMember),
) -> Result<(), Error> {
    storage.read_projection(ProjectionQuery::PresenceMembers, |row| {
        let mut member = PresenceMember::default();
        visit(row, |name, value| {
            match (name, value) {
                (_, ColumnValue::Null) => {}
                (b"id", value) => member.id = text(value)?.into(),
                (b"presence", value) => member.presence = Some(text(value)?.into()),
                (b"doNotDisturbUntil", value) => {
                    member.do_not_disturb_until = Some(timestamp(value)?);
                }
                (b"status", value) => member.status = Some(object(value)?),
                (b"directory", ColumnValue::Integer(value)) => member.directory = value != 0,
                _ => return Err(Error::Codec),
            }
            Ok(())
        })?;
        apply(member);
        Ok(())
    })
}

fn conversation(row: ProjectionRow<'_>) -> Result<Map<String, Value>, Error> {
    let mut fields = Map::new();
    visit(row, |name, cell| {
        let (key, value) = match (name, cell) {
            (_, ColumnValue::Null) => return Ok(()),
            (b"id" | b"kind" | b"title" | b"avatarURL" | b"notificationLevel", cell) => {
                (column_name(name)?, text(cell)?.into())
            }
            (b"unreadCount" | b"memberCount", ColumnValue::Integer(value)) => {
                (column_name(name)?, value.into())
            }
            (b"hasUnread" | b"isMuted" | b"isThreaded", ColumnValue::Integer(value)) => {
                (column_name(name)?, (value != 0).into())
            }
            (b"repliesEnabled" | b"hasUnreadThread", ColumnValue::Integer(value)) if value != 0 => {
                (column_name(name)?, true.into())
            }
            (b"lastReadAt", cell) => ("readPosition", date(cell)?.into()),
            (
                b"lastActivity"
                | b"notificationMuteUntil"
                | b"markedUnreadAt"
                | b"historyClearedBefore"
                | b"latestMainMessageAt",
                cell,
            ) => (column_name(name)?, date(cell)?.into()),
            (b"meeting", cell) => ("meeting", object(cell)?),
            _ => return Ok(()),
        };
        fields.insert(key.into(), value);
        Ok(())
    })?;
    Ok(fields)
}

pub(super) fn member(row: ProjectionRow<'_>, active_provider: bool) -> Result<Value, Error> {
    let mut fields = Map::new();
    visit(row, |name, cell| {
        let value = match (name, cell) {
            (_, ColumnValue::Null) => return Ok(()),
            (b"id" | b"kind" | b"displayName" | b"email" | b"avatarURL", cell) => {
                text(cell)?.into()
            }
            (b"presence", cell) if active_provider => text(cell)?.into(),
            (b"doNotDisturbUntil", cell) if active_provider => date(cell)?.into(),
            (b"status" | b"calendar", cell) if active_provider => object(cell)?,
            _ => return Ok(()),
        };
        fields.insert(column_name(name)?.into(), value);
        Ok(())
    })?;
    Ok(Value::Object(fields))
}

fn visit(
    mut row: ProjectionRow<'_>,
    body: impl FnMut(&[u8], ColumnValue<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    row.visit(body)
}

fn column_name(name: &[u8]) -> Result<&str, Error> {
    core::str::from_utf8(name).map_err(|_| Error::Codec)
}

pub(super) fn text(cell: ColumnValue<'_>) -> Result<&str, Error> {
    match cell {
        ColumnValue::Text(bytes) => core::str::from_utf8(bytes).map_err(|_| Error::Codec),
        _ => Err(Error::Codec),
    }
}

fn object(cell: ColumnValue<'_>) -> Result<Value, Error> {
    let value: Value = serde_json::from_str(text(cell)?).map_err(|_| Error::Codec)?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(Error::Codec)
    }
}

pub(super) fn date(cell: ColumnValue<'_>) -> Result<String, Error> {
    encode_deadline(timestamp(cell)?).map_err(|_| Error::Codec)
}

fn unix_seconds(cell: &ColumnValue<'_>) -> Result<f64, Error> {
    match cell {
        ColumnValue::Real(value) => Ok(*value),
        ColumnValue::Integer(value) => Ok(*value as f64),
        _ => Err(Error::Codec),
    }
}

fn timestamp(cell: ColumnValue<'_>) -> Result<DateTime<Utc>, Error> {
    let seconds = unix_seconds(&cell)?;
    if !(-62_167_219_200.0..253_402_300_800.0).contains(&seconds) {
        return Err(Error::Codec);
    }
    let whole = seconds.floor();
    let nanos = ((seconds - whole) * 1_000_000.0).round() as u32 * 1000;
    DateTime::from_timestamp(
        whole as i64 + i64::from(nanos / 1_000_000_000),
        nanos % 1_000_000_000,
    )
    .ok_or(Error::Codec)
}
