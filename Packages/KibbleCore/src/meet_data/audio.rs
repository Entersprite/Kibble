//! Addressed call audio-stream registration and microphone state messages.

use super::{
    Error,
    Value::{Bytes, Message, Number, PackedNumber},
    dcrpc, fields, identifier, media, number, numeric, payload, required,
};
use crate::protobuf::read_varint;

pub struct Stream<'a> {
    session: &'a str,
    conference: &'a str,
    stream: &'a str,
}

impl<'a> Stream<'a> {
    pub fn new(session: &'a str, conference: &'a str, stream: &'a str) -> Result<Self, Error> {
        let session = media::media_id(session).ok_or(Error::InvalidIdentifier)?;
        if !dcrpc::valid_id(conference) || !dcrpc::valid_id(stream) {
            return Err(Error::InvalidIdentifier);
        }
        Ok(Self {
            session,
            conference,
            stream,
        })
    }

    fn identity(&self) -> [super::Value<'_>; 5] {
        [
            Number(1, 2),
            Number(2, 1),
            Bytes(3, self.session.as_bytes()),
            Bytes(4, self.stream.as_bytes()),
            Bytes(5, self.conference.as_bytes()),
        ]
    }

    fn matches(&self, data: &[u8]) -> Result<bool, Error> {
        Ok(numeric(data, 1)? == Some(2)
            && numeric(data, 2)? == Some(1)
            && context(3, data)?.unwrap_or(self.session) == self.session
            && identifier(data, 4, usize::MAX)? == self.stream
            && context(5, data)?.unwrap_or(self.conference) == self.conference)
    }
}

/// Set microphone state when `ssrc` is absent, or register the sending
/// stream under its current SSRC. The WebRTC host supplies the current header.
pub fn write(
    stream: &Stream<'_>,
    ssrc: Option<u32>,
    muted: bool,
    request: u64,
    header: &[u8],
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if ssrc == Some(0) {
        return Err(Error::InvalidIdentifier);
    }
    dcrpc::check_request(request, header)?;
    let [direction, kind, session, stream_id, conference] = stream.identity();
    let mute = [Number(1, u64::from(muted))];
    let common = [
        direction,
        kind,
        session,
        stream_id,
        conference,
        Message(10, &mute),
    ];
    if let Some(ssrc) = ssrc {
        let source = [PackedNumber(1, u64::from(ssrc))];
        let add = [
            direction,
            kind,
            session,
            stream_id,
            conference,
            Message(8, &source),
            Message(10, &mute),
        ];
        dcrpc::write_request(
            4,
            request,
            header,
            &[Bytes(3, &[]), Message(4, &add)],
            &mut write,
        );
    } else {
        dcrpc::write_request(
            2,
            request,
            header,
            &[Bytes(3, &[]), Message(4, &common)],
            &mut write,
        );
    }
    Ok(())
}

pub fn matches_request(data: &[u8], request: u64) -> bool {
    dcrpc::matches_request(data, request)
}

/// True means a scoped echo was validated. An empty accepted list gives false.
pub fn confirm(
    data: &[u8],
    stream: &Stream<'_>,
    ssrc: Option<u32>,
    muted: bool,
    request: u64,
) -> Result<bool, Error> {
    if !dcrpc::valid_request(request) || ssrc == Some(0) {
        return Err(Error::Malformed);
    }
    let expected = if ssrc.is_some() { 5 } else { 2 };
    let operation = dcrpc::response(data, expected, request)?;
    let Some(echo) = payload(operation, 4)? else {
        return Ok(false);
    };
    if !stream.matches(echo)? || mute_flag(echo)? != u64::from(muted) {
        return Err(Error::Malformed);
    }
    if let Some(expected) = ssrc {
        confirm_ssrc(required(echo, 8)?, expected)?;
    }
    Ok(true)
}

pub(crate) fn mute_flag(stream: &[u8]) -> Result<u64, Error> {
    match payload(stream, 10)? {
        Some(value) => number(value, 1),
        None => Ok(0),
    }
}

fn confirm_ssrc(data: &[u8], expected: u32) -> Result<(), Error> {
    let mut seen = false;
    for (field, bytes) in fields(data).filter(|(field, _)| field.number == 1) {
        if field.wire_type == 0 {
            mark_ssrc(&mut seen, field.varint, expected)?;
        } else if field.wire_type == 2 {
            let mut rest = bytes;
            while !rest.is_empty() {
                let (value, used) = read_varint(rest).ok_or(Error::Malformed)?;
                if used > 5 {
                    return Err(Error::Malformed);
                }
                mark_ssrc(&mut seen, value, expected)?;
                rest = rest.get(used..).ok_or(Error::Malformed)?;
            }
        }
    }
    if seen { Ok(()) } else { Err(Error::Malformed) }
}

fn mark_ssrc(seen: &mut bool, value: u64, expected: u32) -> Result<(), Error> {
    if value != u64::from(expected) || core::mem::replace(seen, true) {
        return Err(Error::Malformed);
    }
    Ok(())
}

fn context(tag: u64, data: &[u8]) -> Result<Option<&str>, Error> {
    match payload(data, tag)? {
        None | Some([]) => Ok(None),
        Some(_) => identifier(data, tag, usize::MAX).map(Some),
    }
}
