use crate::{
    channel::Control,
    channel_json::{self, Aid},
    decimal::channel_integer,
    json::{Cursor, Kind, ScanError},
    webchannel::{Frame, MAXIMUM_CHUNK_LENGTH, inspect_frame},
};
use std::{string::String, vec::Vec};

const MAXIMUM_PENDING_BYTES: usize = MAXIMUM_CHUNK_LENGTH * 3 + 128 * 1024;
const MAXIMUM_BATCH_ARRAYS: usize = 16_384;

/// A complete Google WebChannel array. The payload is the original JSON
/// value, borrowed from the current response buffer during delivery.
pub struct Array<'a> {
    pub aid: i64,
    pub json: &'a [u8],
    pub(super) control: Control,
}

pub(super) fn session(header: &[u8]) -> Option<String> {
    let json = strip_bom(header);
    let session = channel_json::host_session(json).ok()?;
    serde_json::from_slice(json.get(session.literal)?).ok()
}

pub(super) fn append(pending: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ()> {
    if bytes.len() > MAXIMUM_PENDING_BYTES.saturating_sub(pending.len()) {
        return Err(());
    }
    pending.extend_from_slice(bytes);
    Ok(())
}

pub(super) fn arrays(mut pending: &[u8]) -> Result<(usize, Vec<Array<'_>>), ()> {
    let mut consumed = 0;
    let mut arrays = Vec::new();
    loop {
        let (payload_start, end) = match inspect_frame(pending) {
            Frame::Incomplete => return Ok((consumed, arrays)),
            Frame::Complete { payload_start, end } => (payload_start, end),
            _ => return Err(()),
        };
        let payload = strip_bom(pending.get(payload_start..end).ok_or(())?);
        decode(payload, &mut arrays)?;
        pending = pending.get(end..).ok_or(())?;
        consumed += end;
    }
}

fn decode<'a>(payload: &'a [u8], arrays: &mut Vec<Array<'a>>) -> Result<(), ()> {
    let mut valid = true;
    channel_json::host_arrays(payload, |entry| {
        if !valid || arrays.len() == MAXIMUM_BATCH_ARRAYS {
            valid = false;
            return;
        }
        let aid = match entry.aid {
            Aid::Integer(aid) => Some(aid),
            Aid::Number(literal) => payload.get(literal).and_then(channel_integer),
        };
        if let (Some(aid), Some(json)) = (aid, payload.get(entry.payload)) {
            arrays.push(Array {
                aid,
                json,
                control: control(json).unwrap_or(Control::Data),
            });
        } else {
            valid = false;
        }
    })
    .map_err(|_| ())?;
    valid.then_some(()).ok_or(())
}

fn control(payload: &[u8]) -> Result<Control, ScanError> {
    let mut json = Cursor::new(payload);
    if !json.take(b'[') || json.take(b']') {
        return Ok(Control::Data);
    }
    let token = json.value(0)?;
    if !matches!(token.kind, Kind::String { .. }) {
        return Ok(Control::Data);
    }
    let _ = json.take(b',');
    if !json.take(b']') {
        return Ok(Control::Data);
    }
    json.finish()?;
    let literal = payload.get(token.range).ok_or(ScanError)?;
    let result = if let Kind::String { escaped: true } = token.kind {
        let string = serde_json::from_slice::<String>(literal).map_err(|_| ScanError)?;
        match string.as_str() {
            "close" => Control::Close,
            "stop" => Control::Stop,
            _ => Control::Data,
        }
    } else {
        match literal {
            b"\"close\"" => Control::Close,
            b"\"stop\"" => Control::Stop,
            _ => Control::Data,
        }
    };
    Ok(result)
}

fn strip_bom(payload: &[u8]) -> &[u8] {
    payload.strip_prefix(b"\xef\xbb\xbf").unwrap_or(payload)
}
