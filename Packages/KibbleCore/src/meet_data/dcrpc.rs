//! The common addressed envelope for Meet stream control operations.

use super::{
    Error,
    Value::{self, Bytes, Number},
    emit, fields, message_head, number, numeric, payload_len, required, valid,
};

const FRAME_LIMIT: usize = 1_000_000;

pub(super) fn valid_request(value: u64) -> bool {
    (1..=u64::from(u32::MAX)).contains(&value)
}

pub(super) fn check_request(request: u64, header: &[u8]) -> Result<(), Error> {
    if !valid_request(request) || header.is_empty() || header.len() > 10_000 {
        return Err(Error::InvalidIdentifier);
    }
    valid(header)
}

pub(super) fn write_request(
    variant: u64,
    request: u64,
    header: &[u8],
    operation: &[Value<'_>],
    write: &mut impl FnMut(&[u8]),
) {
    let request = [Number(1, request)];
    let header = [Bytes(1, header)];
    emit(&request, write);
    message_head(
        variant,
        payload_len(&header) + payload_len(operation),
        write,
    );
    emit(&header, write);
    emit(operation, write);
}

pub(super) fn matches_request(data: &[u8], request: u64) -> bool {
    data.len() <= FRAME_LIMIT && numeric(data, 1) == Ok(Some(request))
}

pub(super) fn response(data: &[u8], expected: u64, request: u64) -> Result<&[u8], Error> {
    if !matches_request(data, request) || number(required(data, 4)?, 1)? != 0 {
        return Err(Error::Malformed);
    }
    let mut variants = fields(data).filter(|(field, _)| matches!(field.number, 2 | 3 | 5));
    if variants.next().map(|(field, _)| field.number) != Some(expected) || variants.next().is_some()
    {
        return Err(Error::Malformed);
    }
    let operation = required(data, expected)?;
    if numeric(required(operation, 1)?, 1)? != Some(1) {
        return Err(Error::Malformed);
    }
    Ok(operation)
}

pub(super) fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(super) fn wire_text(bytes: &[u8]) -> Option<&str> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    super::utf8(bytes)
}

pub(super) fn text(data: &[u8], tag: u64) -> Result<&str, Error> {
    let value = wire_text(required(data, tag)?).ok_or(Error::Malformed)?;
    if value.is_empty() || value.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
        return Err(Error::Malformed);
    }
    Ok(value)
}
