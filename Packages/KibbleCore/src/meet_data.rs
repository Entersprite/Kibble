//! Portable protobuf framing for the negotiated Meet activity data channels.

pub mod activities;
pub mod audio;
pub mod caption;
pub mod chat;
mod dcrpc;
pub mod host_policy;
pub mod media;
pub mod rtc;
mod video_source;
pub mod video_stream;

use crate::protobuf::{Field, read_field};
use crate::utf8::utf8_scalar_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Malformed,
    InvalidIdentifier,
    Rejected,
}

fn valid(data: &[u8]) -> Result<(), Error> {
    let mut rest = data;
    while !rest.is_empty() {
        let field = read_field(rest).ok_or(Error::Malformed)?;
        rest = rest.get(field.end..).ok_or(Error::Malformed)?;
    }
    Ok(())
}

// Callers that require complete input use valid() or selected() first.
fn fields(mut data: &[u8]) -> impl Iterator<Item = (Field, &[u8])> {
    core::iter::from_fn(move || {
        let field = read_field(data)?;
        let bytes = data.get(field.payload_start..field.end)?;
        data = data.get(field.end..)?;
        Some((field, bytes))
    })
}

fn selected(mut data: &[u8], tag: u64, wire: u8) -> Result<Option<(Field, &[u8])>, Error> {
    let mut selected = None;
    while !data.is_empty() {
        let field = read_field(data).ok_or(Error::Malformed)?;
        if field.number == tag
            && (field.wire_type != wire
                || selected
                    .replace((
                        field,
                        data.get(field.payload_start..field.end)
                            .ok_or(Error::Malformed)?,
                    ))
                    .is_some())
        {
            return Err(Error::Malformed);
        }
        data = data.get(field.end..).ok_or(Error::Malformed)?;
    }
    Ok(selected)
}

fn payload(data: &[u8], tag: u64) -> Result<Option<&[u8]>, Error> {
    Ok(selected(data, tag, 2)?.map(|(_, bytes)| bytes))
}

fn required(data: &[u8], tag: u64) -> Result<&[u8], Error> {
    payload(data, tag)?.ok_or(Error::Malformed)
}

fn numeric(data: &[u8], tag: u64) -> Result<Option<u64>, Error> {
    Ok(selected(data, tag, 0)?.map(|(field, _)| field.varint))
}

fn number(data: &[u8], tag: u64) -> Result<u64, Error> {
    Ok(numeric(data, tag)?.unwrap_or_default())
}

fn present(data: &[u8], tag: u64) -> bool {
    fields(data).any(|(field, _)| field.number == tag)
}

fn repeated(data: &[u8], tag: u64) -> impl Iterator<Item = &[u8]> {
    fields(data).filter_map(move |(field, bytes)| {
        (field.number == tag && field.wire_type == 2).then_some(bytes)
    })
}

fn text(data: &[u8], tag: u64, limit: usize) -> Result<Option<&str>, Error> {
    let Some(bytes) = payload(data, tag)? else {
        return Ok(None);
    };
    if bytes.len() > limit || bytes.iter().any(|&byte| byte == 0) {
        return Err(Error::Malformed);
    }
    Ok(Some(utf8(bytes).ok_or(Error::Malformed)?))
}

fn identifier(data: &[u8], tag: u64, limit: usize) -> Result<&str, Error> {
    text(data, tag, limit)?
        .filter(|text| !text.is_empty() && !text.bytes().any(|byte| matches!(byte, b'\r' | b'\n')))
        .ok_or(Error::Malformed)
}

fn good_text(text: &str, limit: usize) -> bool {
    text.len() <= limit
        && !text.bytes().any(|byte| byte == 0)
        && text.chars().any(|ch| {
            !matches!(ch as u32,
            0x09..=0x0d | 0x20 | 0x85 | 0xa0 | 0x1680 | 0x2000..=0x200b
            | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000)
        })
}

pub(crate) fn utf8(bytes: &[u8]) -> Option<&str> {
    let mut rest = bytes;
    while !rest.is_empty() {
        rest = rest.get(utf8_scalar_width(rest).ok()??..)?;
    }
    // SAFETY: every scalar passed the strict UTF-8 validation above.
    Some(unsafe { core::str::from_utf8_unchecked(bytes) })
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Number(u64, u64),
    PackedNumber(u64, u64),
    PackedSources(u64, &'a [u32]),
    Bytes(u64, &'a [u8]),
    Message(u64, &'a [Value<'a>]),
}

impl Value<'_> {
    fn length(&self) -> usize {
        match self {
            Self::Number(tag, value) => varint_len(tag << 3) + varint_len(*value),
            Self::PackedNumber(tag, value) => message_len(*tag, varint_len(*value)),
            Self::PackedSources(tag, values) => message_len(*tag, packed_sources_len(values)),
            Self::Bytes(tag, value) => message_len(*tag, value.len()),
            Self::Message(tag, fields) => message_len(*tag, payload_len(fields)),
        }
    }

    fn emit(&self, write: &mut impl FnMut(&[u8])) {
        match self {
            Self::Number(tag, value) => {
                varint(tag << 3, write);
                varint(*value, write);
            }
            Self::PackedNumber(tag, value) => {
                message_head(*tag, varint_len(*value), write);
                varint(*value, write);
            }
            Self::PackedSources(tag, values) => {
                message_head(*tag, packed_sources_len(values), write);
                for &value in *values {
                    varint(u64::from(value), write);
                }
            }
            Self::Bytes(tag, value) => {
                message_head(*tag, value.len(), write);
                if !value.is_empty() {
                    write(value);
                }
            }
            Self::Message(tag, fields) => {
                message_head(*tag, payload_len(fields), write);
                emit(fields, write);
            }
        }
    }
}

fn packed_sources_len(values: &[u32]) -> usize {
    values
        .iter()
        .map(|&value| varint_len(u64::from(value)))
        .sum()
}

fn emit(fields: &[Value<'_>], write: &mut impl FnMut(&[u8])) {
    for field in fields {
        field.emit(write);
    }
}

fn payload_len(fields: &[Value<'_>]) -> usize {
    fields.iter().map(Value::length).sum()
}

fn message_len(tag: u64, length: usize) -> usize {
    varint_len(tag << 3 | 2) + varint_len(length as u64) + length
}

fn message_head(tag: u64, length: usize, write: &mut impl FnMut(&[u8])) {
    varint(tag << 3 | 2, write);
    varint(length as u64, write);
}

fn varint_len(value: u64) -> usize {
    (64 - value.leading_zeros()).max(1).div_ceil(7) as usize
}

fn varint(mut value: u64, write: &mut impl FnMut(&[u8])) {
    let mut bytes = [0; 10];
    let mut len = 0;
    while value >= 128 {
        bytes[len] = value as u8 | 0x80;
        value >>= 7;
        len += 1;
    }
    bytes[len] = value as u8;
    if let Some(encoded) = bytes.get(..=len) {
        write(encoded);
    }
}
