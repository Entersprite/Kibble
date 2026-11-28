use super::super::{DeliveredEvent, EventCursor, EventPage, WireError, encode};
use super::{projection, records::equivalent};
use crate::storage::{Error, JournalPage, Storage};
use serde_json::{Value, value::to_raw_value};
use std::{borrow::ToOwned, string::String, vec::Vec};

pub(super) struct ReadEvents {
    pub cursor: Option<EventCursor>,
    pub limit: i64,
    pub attachment: Option<String>,
}

impl ReadEvents {
    pub fn decode(payload: &Value) -> Result<Self, WireError> {
        let fields = payload.as_object().ok_or(WireError::WrongType)?;
        let required = |key| {
            let value = fields.get(key).ok_or(WireError::MissingField)?;
            if value.is_null() {
                Err(WireError::NullField)
            } else {
                Ok(value)
            }
        };
        let limit = required("limit")?;
        let limit = limit
            .as_i64()
            .or_else(|| {
                let float = limit.as_f64()?;
                (float.fract() == 0.0
                    && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&float))
                .then_some(float as i64)
            })
            .ok_or(if limit.is_number() {
                WireError::InvalidValue
            } else {
                WireError::WrongType
            })?;
        let cursor = fields
            .get("cursor")
            .filter(|value| !value.is_null())
            .map(|value| EventCursor::decode(&encode(value)?))
            .transpose()?;
        let attachment = match fields.get("clientAttachmentID") {
            None | Some(Value::Null) => None,
            Some(Value::String(token)) => Some(token.clone()),
            _ => return Err(WireError::WrongType),
        };
        Ok(Self {
            cursor,
            limit,
            attachment,
        })
    }
}

pub(super) fn checkpoint(storage: &Storage<'_>, account: &str) -> Result<EventCursor, Error> {
    let mut stream = String::new();
    let sequence = storage.account_checkpoint(|bytes| {
        stream.push_str(core::str::from_utf8(bytes).map_err(|_| Error::Codec)?);
        Ok(())
    })?;
    Ok(EventCursor {
        account_id: account.to_owned(),
        stream_id: stream,
        sequence,
    })
}

pub(super) fn page(
    storage: &Storage<'_>,
    account: &str,
    cursor: Option<&EventCursor>,
    limit: i64,
    active_provider: bool,
    selected_conversation: Option<&str>,
    frame_limit: usize,
) -> Result<EventPage, Error> {
    let mut checkpoint = checkpoint(storage, account)?;
    let resume = cursor.filter(|cursor| {
        equivalent(&cursor.account_id, &checkpoint.account_id)
            && equivalent(&cursor.stream_id, &checkpoint.stream_id)
    });
    let mut events = Vec::new();
    let result = storage.read_journal(
        resume.map(|cursor| cursor.sequence),
        checkpoint.sequence,
        limit,
        |sequence, bytes| {
            let event: Value = serde_json::from_slice(bytes).map_err(|_| Error::Codec)?;
            if !event.is_object() {
                return Err(Error::Codec);
            }
            events.push(DeliveredEvent {
                cursor: EventCursor {
                    sequence,
                    ..checkpoint.clone()
                },
                event: to_raw_value(&event).map_err(|_| Error::Codec)?,
                is_live_arrival: false,
            });
            Ok(())
        },
    )?;
    let (snapshot, has_more) = match result {
        JournalPage::Replace => {
            let snapshot = projection::snapshot(
                storage,
                active_provider,
                selected_conversation,
                snapshot_limit(&checkpoint, frame_limit)?,
            )?;
            (
                Some(to_raw_value(&snapshot).map_err(|_| Error::Codec)?),
                false,
            )
        }
        JournalPage::Replay {
            delivered,
            has_more,
        } => {
            checkpoint = if events.is_empty() {
                resume.cloned().ok_or(Error::Codec)?
            } else {
                EventCursor {
                    sequence: delivered,
                    ..checkpoint
                }
            };
            (None, has_more)
        }
    };
    Ok(EventPage {
        checkpoint,
        events,
        snapshot,
        has_more,
    })
}

fn snapshot_limit(cursor: &EventCursor, frame_limit: usize) -> Result<usize, Error> {
    use crate::event_page;
    let mut overhead = 0;
    event_page::write(
        event_page::Page {
            checkpoint: event_page::Cursor {
                account: cursor.account_id.as_bytes(),
                stream: cursor.stream_id.as_bytes(),
                sequence: cursor.sequence,
            },
            snapshot: Some(b""),
            has_more: false,
        },
        core::iter::empty(),
        |bytes| overhead += bytes.len(),
    )
    .map_err(|_| Error::FrameTooLarge)?;
    Ok(frame_limit.saturating_sub(overhead))
}
