//! Media-session envelopes and the server's negotiated SCTP assignments.

use super::{
    Error,
    Value::{Bytes, Message, Number},
    emit, fields, identifier, numeric, repeated, required, valid,
};

const CONFIG_LIMIT: usize = 500_000;
const CHANNEL_LIMIT: usize = 32;
const ACTIVITY_LABELS: [&[u8]; 3] = [b"reactions", b"meet_messages", b"captions_v2"];

pub struct Session<'a> {
    pub name: &'a str,
    pub server_configuration: &'a [u8],
}

pub fn media_id(name: &str) -> Option<&str> {
    name.strip_prefix("mediasessions/").filter(|id| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

pub fn write_session(configuration: &[u8], mut write: impl FnMut(&[u8])) -> Result<(), Error> {
    valid(configuration)?;
    if configuration.is_empty() || configuration.len() > CONFIG_LIMIT {
        return Err(Error::InvalidIdentifier);
    }
    emit(&[Message(1, &[Bytes(3, configuration)])], &mut write);
    Ok(())
}

pub fn client_configuration(request: &[u8]) -> Result<&[u8], Error> {
    let session = required(request, 1)?;
    let configuration = required(session, 3)?;
    // The request is only a client offer, without a name, server config, or another session.
    if fields(request).count() != 1
        || fields(session).count() != 1
        || configuration.is_empty()
        || configuration.len() > CONFIG_LIMIT
    {
        return Err(Error::Malformed);
    }
    valid(configuration)?;
    Ok(configuration)
}

pub fn session(response: &[u8]) -> Result<Session<'_>, Error> {
    let name = identifier(response, 1, 142)?;
    media_id(name).ok_or(Error::Malformed)?;
    let server_configuration = required(response, 2)?;
    if server_configuration.is_empty() {
        return Err(Error::Malformed);
    }
    valid(server_configuration)?;
    Ok(Session {
        name,
        server_configuration,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelError {
    Configuration = 1,
    ChannelList,
    Descriptor,
    Ambiguous,
    MissingIdentifier,
    Identifier,
    Ordering,
    Reliability,
    ReliabilityEncoding,
    ReliabilityLimit,
    Compression,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reliability {
    Reliable,
    Lifetime(u16),
    Retransmits(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub id: u16,
    pub ordered: bool,
    pub reliability: Reliability,
    pub compression: Compression,
}

/// The host applies the original structured offer before the answer. Append
/// only the three native activity descriptors, leaving its DTLS/ICE bytes intact.
pub fn write_activity_offers(gzip_captions: bool, mut write: impl FnMut(&[u8])) {
    for (index, label) in ACTIVITY_LABELS.into_iter().enumerate() {
        let codec = if index == 2 && gzip_captions {
            Bytes(7, b"\x01\x02")
        } else {
            Number(7, 1)
        };
        emit(
            &[Message(
                17,
                &[Bytes(1, label), Number(2, 1), Number(4, 1), codec],
            )],
            &mut write,
        );
    }
}

pub fn stream_control(configuration: &[u8]) -> Result<Option<Channel>, ChannelError> {
    validate_channels(configuration)?;
    match selected_descriptor(configuration, b"dcrpc")? {
        Some(descriptor) => assigned(descriptor, false).map(Some),
        None => Ok(None),
    }
}

pub fn activity_channels(
    configuration: &[u8],
    gzip_captions: bool,
) -> Result<[Option<Channel>; 3], ChannelError> {
    validate_channels(configuration)?;
    Ok(core::array::from_fn(|index| {
        let label = ACTIVITY_LABELS.get(index)?;
        let descriptor = selected_descriptor(configuration, label).ok()??;
        let channel = assigned(descriptor, index == 2 && gzip_captions).ok()?;
        // Each descriptor contributes each ID once, even when its other
        // optional fields are unusable. No two channels can share an SCTP ID.
        let uses = repeated(configuration, 12)
            .filter(|descriptor| {
                fields(descriptor).any(|(field, _)| {
                    field.number == 3
                        && field.wire_type == 0
                        && field.varint == u64::from(channel.id)
                })
            })
            .take(2)
            .count();
        (uses == 1).then_some(channel)
    }))
}

fn validate_channels(configuration: &[u8]) -> Result<(), ChannelError> {
    if configuration.len() > CONFIG_LIMIT || valid(configuration).is_err() {
        return Err(ChannelError::Configuration);
    }
    for (seen, (field, _)) in fields(configuration)
        .filter(|(field, _)| field.number == 12)
        .enumerate()
    {
        if field.wire_type != 2 || seen == CHANNEL_LIMIT {
            return Err(ChannelError::ChannelList);
        }
    }
    Ok(())
}

fn selected_descriptor<'a>(
    configuration: &'a [u8],
    label: &[u8],
) -> Result<Option<&'a [u8]>, ChannelError> {
    let mut descriptors = repeated(configuration, 12)
        .filter(|descriptor| repeated(descriptor, 1).any(|candidate| candidate == label));
    let selected = descriptors.next();
    if descriptors.next().is_some() {
        return Err(ChannelError::Ambiguous);
    }
    Ok(selected)
}

fn assigned(descriptor: &[u8], allows_gzip: bool) -> Result<Channel, ChannelError> {
    identifier(descriptor, 1, usize::MAX).map_err(|_| ChannelError::Descriptor)?;
    let id = numeric(descriptor, 3)
        .map_err(|_| ChannelError::Identifier)?
        .ok_or(ChannelError::MissingIdentifier)?;
    if id >= u64::from(u16::MAX) {
        return Err(ChannelError::Identifier);
    }
    let ordered = numeric(descriptor, 2)
        .map_err(|_| ChannelError::Ordering)?
        .unwrap_or_default();
    if ordered > 1 {
        return Err(ChannelError::Ordering);
    }
    let reliability = reliability(descriptor)?;
    let compression = compression(descriptor, allows_gzip)?;
    Ok(Channel {
        id: id as u16,
        ordered: ordered == 1,
        reliability,
        compression,
    })
}

fn reliability(descriptor: &[u8]) -> Result<Reliability, ChannelError> {
    let Some((field, _)) = fields(descriptor)
        .filter(|(field, _)| (4..=6).contains(&field.number))
        .last()
    else {
        return Ok(Reliability::Reliable);
    };
    if field.wire_type != 0 {
        return Err(ChannelError::ReliabilityEncoding);
    }
    if field.number == 4 {
        return if field.varint <= 1 {
            Ok(Reliability::Reliable)
        } else {
            Err(ChannelError::Reliability)
        };
    }
    let limit = u16::try_from(field.varint).map_err(|_| ChannelError::ReliabilityLimit)?;
    Ok(if field.number == 5 {
        Reliability::Lifetime(limit)
    } else {
        Reliability::Retransmits(limit)
    })
}

fn compression(descriptor: &[u8], allows_gzip: bool) -> Result<Compression, ChannelError> {
    let mut count = 0;
    let mut first = None;
    for (field, bytes) in fields(descriptor).filter(|(field, _)| field.number == 7) {
        match field.wire_type {
            0 if field.varint <= 2 => {
                first.get_or_insert(field.varint as u8);
                count += 1;
            }
            2 if bytes.len() <= 8 && bytes.iter().all(|&value| value <= 2) => {
                if let Some(&preference) = bytes.first() {
                    first.get_or_insert(preference);
                }
                count += bytes.len();
            }
            _ => return Err(ChannelError::Compression),
        }
        if count > 8 {
            return Err(ChannelError::Compression);
        }
    }
    match first {
        None | Some(0 | 1) => Ok(Compression::None),
        Some(2) if allows_gzip => Ok(Compression::Gzip),
        _ => Err(ChannelError::Compression),
    }
}
