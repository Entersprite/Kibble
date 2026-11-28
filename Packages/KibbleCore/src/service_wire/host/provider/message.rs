use super::fields::{Fields, equivalent};
use crate::{
    service_wire::{encode, value},
    storage::{
        ColumnValue, Error, MessageIdentity, MessageRow, MessageVersion, ProjectionQuery, Storage,
    },
};
use serde_json::Value;
use std::vec::Vec;

pub(super) fn identity(fields: Fields<'_>) -> Result<MessageIdentity<'_>, Error> {
    Ok(MessageIdentity {
        id: fields.text("id")?.as_bytes(),
        conversation: fields.text("conversationID")?.as_bytes(),
        local_id: fields.optional_text("localID")?.map(str::as_bytes),
        created_at: fields.time("createdAt")?.ok_or(Error::Codec)?,
    })
}

#[cfg(feature = "service-runtime")]
pub(super) fn visible_in_query(storage: &Storage<'_>, fields: Fields<'_>) -> Result<bool, Error> {
    let identity = identity(fields)?;
    Ok(
        storage.may_restore_conversation(identity.conversation, None)?
            && !storage.cleared_history(&identity)?
            && !storage
                .current_message_version(identity.id)?
                .is_some_and(|version| version.deleted),
    )
}

pub(super) fn version(fields: Fields<'_>) -> Result<MessageVersion, Error> {
    let edited = fields.time("editedAt")?;
    Ok(MessageVersion {
        edited_at: edited.unwrap_or(0.0),
        has_edit: edited.is_some(),
        deleted: fields.boolean("isDeleted")?.unwrap_or(false),
    })
}

pub(super) fn upsert(
    storage: &mut Storage<'_>,
    fields: Fields<'_>,
    keeping: bool,
) -> Result<(), Error> {
    let identity = identity(fields)?;
    let deleted = fields.boolean("isDeleted")?.unwrap_or(false);
    let preserved = if keeping && !deleted {
        reactions(storage, identity.id)?
    } else {
        None
    };
    let reactions = match preserved {
        Some(bytes) => bytes,
        None => array_json(fields, "reactions")?,
    };
    let attachments = array_json(fields, "attachments")?;
    let mentions = array_json(fields, "mentions")?;
    let links = array_json(fields, "links")?;
    let cards = array_json(fields, "cards")?;
    let call_status = fields.optional_text("callStatus")?.filter(|_| !deleted);
    let call_metadata = fields.json("callMetadata")?.filter(|_| !deleted);
    let content = fields.json("content")?;
    let activity = fields.optional_text("activity")?.filter(|_| !deleted);
    let row = MessageRow {
        identity,
        thread: fields.text("threadID")?.as_bytes(),
        sender: fields.text("sender")?.as_bytes(),
        text: fields.optional_text("text")?.unwrap_or("").as_bytes(),
        reactions: &reactions,
        attachments: &attachments,
        mentions: &mentions,
        links: &links,
        cards: &cards,
        call_status: call_status.map(str::as_bytes),
        call_metadata: call_metadata.as_deref(),
        content: content.as_deref(),
        activity: activity.map(str::as_bytes),
        edited_at: fields.time("editedAt")?,
        deleted,
        reply: fields.boolean("isReply")?.unwrap_or(false),
    };
    if !storage.prepare_message(&row.identity)? {
        return Ok(());
    }
    if unchanged(storage, &row)? {
        storage.verify_message_history(row.identity.id)?;
    } else {
        storage.persist_message(&row)?;
    }
    if keeping && !deleted {
        storage.advance_message_activity(&row.identity)?;
    }
    Ok(())
}

pub(super) fn set_reactions(
    storage: &mut Storage<'_>,
    id: &[u8],
    values: &[Value],
) -> Result<(), Error> {
    let Some(existing) = reactions(storage, id)? else {
        return Ok(());
    };
    let incoming = Value::Array(values.to_vec());
    if !values_match(&json(&existing)?, &incoming) {
        storage.set_reactions(id, &encode(&incoming).map_err(|_| Error::Codec)?)?;
    }
    Ok(())
}

fn array_json(fields: Fields<'_>, key: &str) -> Result<Vec<u8>, Error> {
    if let Some(value) = fields.value(key) {
        fields.array(key)?;
        encode(value).map_err(|_| Error::Codec)
    } else {
        Ok(b"[]".to_vec())
    }
}

fn reactions(storage: &Storage<'_>, id: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let mut result = None;
    storage.read_projection(ProjectionQuery::MessageReactions(id), |mut row| {
        row.visit(|_, cell| {
            let bytes = text(cell)?.ok_or(Error::Codec)?;
            if !json(bytes)?.is_array() {
                return Err(Error::Codec);
            }
            result = Some(bytes.to_vec());
            Ok(())
        })
    })?;
    Ok(result)
}

fn unchanged(storage: &Storage<'_>, message: &MessageRow<'_>) -> Result<bool, Error> {
    let mut unchanged = false;
    storage.read_projection(
        ProjectionQuery::RawMessage(message.identity.id),
        |mut row| {
            unchanged = true;
            row.visit(|name, cell| {
                unchanged &= same_column(message, name, cell)?;
                Ok(())
            })
        },
    )?;
    Ok(unchanged)
}

fn same_column(
    message: &MessageRow<'_>,
    name: &[u8],
    cell: ColumnValue<'_>,
) -> Result<bool, Error> {
    let expected = match name {
        b"id" => Some(message.identity.id),
        b"conversationID" => Some(message.identity.conversation),
        b"threadID" => Some(message.thread),
        b"sender" => Some(message.sender),
        b"text" => Some(message.text),
        b"localID" => message.identity.local_id,
        b"callStatus" => message.call_status,
        b"activity" => message.activity,
        b"createdAt" => return Ok(time(cell)? == Some(message.identity.created_at)),
        b"editedAt" => return Ok(time(cell)? == message.edited_at),
        b"isDeleted" => return Ok((integer(cell)? != 0) == message.deleted),
        b"isReply" => return Ok((integer(cell)? != 0) == message.reply),
        b"reactions" => return same_json(text(cell)?, Some(message.reactions)),
        b"attachments" => return same_json(text(cell)?, Some(message.attachments)),
        b"mentions" => return same_json(text(cell)?, Some(message.mentions)),
        b"links" => return same_json(text(cell)?, Some(message.links)),
        b"cards" => return same_json(text(cell)?, Some(message.cards)),
        b"callMetadata" => return same_json(text(cell)?, message.call_metadata),
        b"content" => return same_json(text(cell)?, message.content),
        _ => return Ok(true),
    };
    Ok(match (text(cell)?, expected) {
        (Some(left), Some(right)) => equivalent(left, right),
        (None, None) => true,
        _ => false,
    })
}

fn text(cell: ColumnValue<'_>) -> Result<Option<&[u8]>, Error> {
    match cell {
        ColumnValue::Text(value) => Ok(Some(value)),
        ColumnValue::Null => Ok(None),
        _ => Err(Error::Codec),
    }
}

fn integer(cell: ColumnValue<'_>) -> Result<i64, Error> {
    match cell {
        ColumnValue::Integer(value) => Ok(value),
        _ => Err(Error::Codec),
    }
}

fn time(cell: ColumnValue<'_>) -> Result<Option<f64>, Error> {
    match cell {
        ColumnValue::Real(value) => Ok(Some(value)),
        ColumnValue::Integer(value) => Ok(Some(value as f64)),
        ColumnValue::Null => Ok(None),
        _ => Err(Error::Codec),
    }
}

fn json(bytes: &[u8]) -> Result<Value, Error> {
    value::parse(bytes)
        .and_then(value::payload)
        .map_err(|_| Error::Codec)
}

fn same_json(left: Option<&[u8]>, right: Option<&[u8]>) -> Result<bool, Error> {
    match (left, right) {
        (Some(left), Some(right)) if left != right => Ok(values_match(&json(left)?, &json(right)?)),
        _ => Ok(left == right),
    }
}

pub(super) fn values_match(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::String(left), Value::String(right)) => {
            equivalent(left.as_bytes(), right.as_bytes())
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| values_match(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| values_match(value, other))
                })
        }
        _ => left == right,
    }
}
