use super::{
    WireError,
    value::{object, parse, string},
};
use crate::event_page::{self, Error};
use serde_json::value::RawValue;
use std::{borrow::ToOwned, boxed::Box, string::String, vec::Vec};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventCursor {
    pub account_id: String,
    pub stream_id: String,
    pub sequence: u64,
}

impl EventCursor {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        Self::read(parse(bytes)?)
    }

    fn read(raw: &RawValue) -> Result<Self, WireError> {
        let mut fields = object(raw)?;
        let account_id = string(fields.required("accountID")?)?;
        let stream_id = string(fields.required("streamID")?)?;
        let sequence = string(fields.required("sequence")?)?;
        if !sequence.bytes().all(|byte| byte.is_ascii_digit())
            || (sequence.len() > 1 && sequence.starts_with('0'))
        {
            return Err(WireError::InvalidValue);
        }
        Ok(Self {
            account_id,
            stream_id,
            sequence: sequence.parse().map_err(|_| WireError::InvalidValue)?,
        })
    }

    fn borrow(&self) -> event_page::Cursor<'_> {
        event_page::Cursor {
            account: self.account_id.as_bytes(),
            stream: self.stream_id.as_bytes(),
            sequence: self.sequence,
        }
    }
}

#[derive(Debug)]
pub struct DeliveredEvent {
    pub cursor: EventCursor,
    /// The complete serialized domain event, including extension fields.
    pub event: Box<RawValue>,
    pub is_live_arrival: bool,
}

impl DeliveredEvent {
    fn read(raw: &RawValue) -> Result<Self, WireError> {
        let mut fields = object(raw)?;
        let cursor = EventCursor::read(fields.required("cursor")?)?;
        let event = fields.required("event")?;
        require_shape(event, b'{')?;
        Ok(Self {
            cursor,
            event: event.to_owned(),
            is_live_arrival: boolean(fields.required("isLiveArrival")?)?,
        })
    }
}

#[derive(Debug)]
pub struct EventPage {
    pub checkpoint: EventCursor,
    pub events: Vec<DeliveredEvent>,
    /// The serialized snapshot array. Its ordering and payloads are opaque.
    pub snapshot: Option<Box<RawValue>>,
    pub has_more: bool,
}

impl EventPage {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut fields = object(parse(bytes)?)?;
        let checkpoint = EventCursor::read(fields.required("checkpoint")?)?;
        let events = array(fields.required("events")?)?
            .into_iter()
            .map(DeliveredEvent::read)
            .collect::<Result<_, _>>()?;
        let snapshot = fields.optional("snapshot");
        if let Some(snapshot) = snapshot {
            require_shape(snapshot, b'[')?;
        }
        Ok(Self {
            checkpoint,
            events,
            snapshot: snapshot.map(RawValue::to_owned),
            has_more: boolean(fields.required("hasMore")?)?,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut output = Vec::new();
        let page = event_page::Page {
            checkpoint: self.checkpoint.borrow(),
            snapshot: self.snapshot.as_ref().map(|value| value.get().as_bytes()),
            has_more: self.has_more,
        };
        let events = self.events.iter().map(|event| {
            Ok(event_page::Event {
                cursor: event.cursor.borrow(),
                value: event.event.get().as_bytes(),
                live: event.is_live_arrival,
            })
        });
        event_page::write(page, events, |part| output.extend_from_slice(part))?;
        Ok(output)
    }
}

fn array(raw: &RawValue) -> Result<Vec<&RawValue>, WireError> {
    serde_json::from_str(require_shape(raw, b'[')?).map_err(|_| WireError::InvalidValue)
}

fn require_shape(raw: &RawValue, opening: u8) -> Result<&str, WireError> {
    match raw.get().as_bytes().first() {
        Some(&byte) if byte == opening => Ok(raw.get()),
        Some(b'n') => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}

fn boolean(raw: &RawValue) -> Result<bool, WireError> {
    match raw.get() {
        "true" => Ok(true),
        "false" => Ok(false),
        "null" => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}
