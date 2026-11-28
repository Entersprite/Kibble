use crate::{
    channel_http::RpcError,
    channel_json::{Aid, host_arrays},
    decimal::channel_integer,
    protobuf::read_field,
};
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use serde_json::Value;
use std::{string::String, vec::Vec};

const INVALID: RpcError = RpcError::ResponseCredentials;
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Clone)]
pub(crate) struct Ring {
    pub id: String,
    pub reference: String,
    pub dm: String,
    pub token: Option<String>,
    pub client: Option<String>,
    pub source: u64,
}

pub(crate) enum Event {
    Started,
    Ring(Ring),
    Ended(String),
}

pub(super) fn identifier(value: &str, maximum: usize) -> Option<&str> {
    ((1..=maximum).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(value)
}

pub(super) fn sid(value: &Value) -> Option<&str> {
    (value[0] == "c").then_some(())?;
    identifier(value[1].as_str()?, 4096)
}

pub(super) fn arrays(
    input: &[u8],
    aid: &mut i64,
    mut deliver: impl FnMut(&Value) -> Result<(), RpcError>,
) -> Result<usize, RpcError> {
    let input = input.strip_prefix(b"\xef\xbb\xbf").unwrap_or(input);
    let mut entries = Vec::new();
    host_arrays(input, |entry| entries.push(entry)).map_err(|_| INVALID)?;
    let count = entries.len();
    for entry in entries {
        let next = match entry.aid {
            Aid::Integer(value) => value,
            Aid::Number(range) => channel_integer(&input[range]).ok_or(INVALID)?,
        };
        if next < 0 {
            return Err(INVALID);
        }
        if next <= *aid && next != 0 {
            continue;
        }
        let value = serde_json::from_slice(&input[entry.payload]).map_err(|_| INVALID)?;
        deliver(&value)?;
        *aid = (*aid).max(next);
    }
    Ok(count)
}

pub(super) fn events(
    data: &Value,
    mut deliver: impl FnMut(Event) -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    if data[0] == "stop" || data[0] == "close" {
        return Err(RpcError::Transport);
    }
    let Some(outer) = data.as_array().filter(|outer| outer.len() == 1) else {
        return Ok(());
    };
    let Some(watches) = outer[0][0].as_array() else {
        return Ok(());
    };
    if watches.len() > 256 {
        return Err(INVALID);
    }
    for watch in watches {
        if watch[0].as_u64() != Some(1) && watch[0] != "1" {
            continue;
        }
        if watch[2].is_array() {
            return Err(RpcError::Transport);
        }
        let event = &watch[1];
        if event[0].is_array() {
            deliver(Event::Started)?;
        }
        if let Some(changes) = event[1][0].as_array() {
            if changes.len() > 256 {
                return Err(INVALID);
            }
            for change in changes {
                if !change[5].is_array() || !(change[2].is_number() || change[2].is_string()) {
                    continue;
                }
                if let Some(encoded) = change[1].as_str() {
                    if let Some(event) = notification(encoded)? {
                        deliver(event)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn notification(encoded: &str) -> Result<Option<Event>, RpcError> {
    if encoded.len() > 90_000 {
        return Err(INVALID);
    }
    let normal = encoded.replace('-', "+").replace('_', "/");
    let body = BASE64.decode(normal).map_err(|_| INVALID)?;
    if !(1..=64_000).contains(&body.len()) {
        return Err(INVALID);
    }
    let mut variant = None;
    fields(&body, |part, value| {
        if matches!(part.number, 1 | 2 | 4 | 5 | 6) {
            if variant.is_some() || part.wire_type != 2 {
                return Err(INVALID);
            }
            variant = Some((part.number, value));
        }
        Ok(())
    })?;
    match variant {
        Some((1, bytes)) => ring(bytes),
        Some((2, bytes)) => {
            let fields = Fields::read(bytes)?;
            // Validate a supplied reason even though the receipt only retires the offer.
            fields.number(2)?;
            Ok(Some(Event::Ended(
                fields.text(1, 4096)?.ok_or(INVALID)?.into(),
            )))
        }
        _ => Ok(None),
    }
}

fn ring(body: &[u8]) -> Result<Option<Event>, RpcError> {
    let fields = Fields::read(body)?;
    let kind = fields.number(12)?.ok_or(INVALID)?;
    if fields.number(4)?.ok_or(INVALID)? != 1 || kind == 0 {
        return Ok(None);
    }
    Ok(Some(Event::Ring(Ring {
        id: fields.text(1, 4096)?.ok_or(INVALID)?.into(),
        reference: fields.text(2, 4096)?.ok_or(INVALID)?.into(),
        dm: fields.text(11, 256)?.ok_or(INVALID)?.into(),
        token: fields.text(7, 16384)?.map(String::from),
        client: fields.text(8, 4096)?.map(String::from),
        source: fields.number(18)?.unwrap_or_default(),
    })))
}

type Part = crate::protobuf::Field;

fn fields<'a>(
    mut input: &'a [u8],
    mut visit: impl FnMut(Part, &'a [u8]) -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    while !input.is_empty() {
        let part = read_field(input).ok_or(INVALID)?;
        visit(part, &input[part.payload_start..part.end])?;
        input = &input[part.end..];
    }
    Ok(())
}

struct Fields<'a>([Option<(Part, &'a [u8])>; 19]);

impl<'a> Fields<'a> {
    fn read(data: &'a [u8]) -> Result<Self, RpcError> {
        let mut result = Self([None; 19]);
        fields(data, |part, value| {
            if matches!(part.number, 1 | 2 | 4 | 7 | 8 | 11 | 12 | 18)
                && result.0[part.number as usize]
                    .replace((part, value))
                    .is_some()
            {
                return Err(INVALID);
            }
            Ok(())
        })?;
        Ok(result)
    }

    fn text(&self, tag: usize, maximum: usize) -> Result<Option<&'a str>, RpcError> {
        self.0[tag]
            .map(|(part, value)| {
                if part.wire_type != 2 {
                    return Err(INVALID);
                }
                core::str::from_utf8(value)
                    .ok()
                    .and_then(|value| identifier(value, maximum))
                    .ok_or(INVALID)
            })
            .transpose()
    }

    fn number(&self, tag: usize) -> Result<Option<u64>, RpcError> {
        self.0[tag]
            .map(|(part, _)| (part.wire_type == 0).then_some(part.varint).ok_or(INVALID))
            .transpose()
    }
}
