//! Camera, presentation and addressed downstream observations on Meet's dcrpc channel.

pub use super::video_source::VideoSource;
use super::{
    Error, Value,
    Value::{Bytes, Message, Number},
    dcrpc, media, numeric, payload, repeated, required,
};

const MALFORMED: Error = Error::Malformed;
const MAX_STREAMS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Context<'a> {
    session: &'a str,
    conference: &'a str,
}

impl<'a> Context<'a> {
    pub fn new(session: &'a str, conference: &'a str) -> Result<Self, Error> {
        let session = media::media_id(session).ok_or(Error::InvalidIdentifier)?;
        if !dcrpc::valid_id(conference) {
            return Err(Error::InvalidIdentifier);
        }
        Ok(Self {
            session,
            conference,
        })
    }

    pub fn write_identity(&self, direction: u64, stream: &str, mut write: impl FnMut(&[u8])) {
        super::emit(&self.identity(direction, stream), &mut write);
    }

    fn identity<'s>(&'s self, direction: u64, stream: &'s str) -> [Value<'s>; 5] {
        [
            Number(1, direction),
            Number(2, 2),
            Bytes(3, self.session.as_bytes()),
            Bytes(4, stream.as_bytes()),
            Bytes(5, self.conference.as_bytes()),
        ]
    }

    fn matches(&self, data: &[u8], direction: u64, kind: u64, stream: &str) -> Result<bool, Error> {
        Ok(uint(data, 1)? == direction
            && uint(data, 2)? == kind
            && dcrpc::text(data, 4)? == stream
            && inherited(data, 3, self.session)?
            && inherited(data, 5, self.conference)?)
    }
}

pub enum Request<'a> {
    Register {
        source: VideoSource,
        camera: bool,
    },
    Mute {
        muted: bool,
    },
    Search,
    View {
        stream: &'a Downstream<'a>,
        enabled: bool,
    },
}

pub fn write(
    context: &Context<'_>,
    request: Request<'_>,
    id: u64,
    header: &[u8],
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    let device = if let Request::View { stream, .. } = request {
        if stream.context != *context {
            return Err(Error::InvalidIdentifier);
        }
        payload(stream.descriptor, 6)?
    } else {
        None
    };
    dcrpc::check_request(id, header)?;
    match request {
        Request::Register { source, camera } => {
            let [direction, kind, session, stream, conference] = context.identity(2, "video");
            source.with_fields(|source| {
                let register = [
                    direction,
                    kind,
                    session,
                    stream,
                    conference,
                    Message(8, source),
                    Message(10, &[Number(1, 1)]),
                    Number(11, u64::from(camera)),
                ];
                write_stream(4, id, header, &register, &mut write);
            })?;
        }
        Request::Mute { muted } => {
            let [direction, kind, session, stream, conference] = context.identity(2, "video");
            let mute = [Number(1, u64::from(muted))];
            let changes = [
                direction,
                kind,
                session,
                stream,
                conference,
                Message(10, &mute),
            ];
            write_stream(2, id, header, &changes, &mut write);
        }
        Request::Search => {
            let fields = [
                Number(2, 1),
                Bytes(3, context.session.as_bytes()),
                Bytes(5, b""),
            ];
            dcrpc::write_request(3, id, header, &fields, &mut write);
        }
        Request::View { stream, enabled } => {
            let dimensions = [Number(1, 720), Number(2, 1280), Number(3, 30)];
            let selection = [Number(2, u64::from(enabled)), Message(3, &dimensions)];
            let selection = if enabled {
                &selection[..]
            } else {
                selection.get(..1).ok_or(MALFORMED)?
            };
            let [direction, kind, session, id_field, conference] = context.identity(1, stream.id);
            stream.source.with_fields(|source| {
                let fields = [
                    direction,
                    kind,
                    session,
                    id_field,
                    conference,
                    Message(8, source),
                    Message(9, selection),
                    Bytes(6, device.unwrap_or_default()),
                ];
                if let Some(fields) = fields.get(..if device.is_some() { 8 } else { 7 }) {
                    write_stream(2, id, header, fields, &mut write);
                }
            })?;
        }
    }
    Ok(())
}

fn write_stream(
    variant: u64,
    id: u64,
    header: &[u8],
    fields: &[Value<'_>],
    write: &mut impl FnMut(&[u8]),
) {
    dcrpc::write_request(
        variant,
        id,
        header,
        &[Bytes(3, b""), Message(4, fields)],
        write,
    );
}

pub fn confirm(
    data: &[u8],
    context: &Context<'_>,
    source: Option<VideoSource>,
    muted: bool,
    camera: Option<bool>,
    id: u64,
) -> Result<(), Error> {
    let operation = dcrpc::response(data, if source.is_some() { 5 } else { 2 }, id)?;
    let Some(echo) = echo(operation)? else {
        return Ok(());
    };
    if !context.matches(echo, 2, 2, "video")? || mute(echo)? != muted {
        return Err(MALFORMED);
    }
    if let Some(camera) = camera {
        if camera_flag(echo)? != camera {
            return Err(MALFORMED);
        }
    }
    if let Some(source) = source {
        if VideoSource::parse(required(echo, 8)?)? != source {
            return Err(MALFORMED);
        }
    }
    Ok(())
}

pub fn confirm_view(
    data: &[u8],
    context: &Context<'_>,
    stream: &Downstream<'_>,
    id: u64,
) -> Result<(), Error> {
    if stream.context != *context {
        return Err(Error::InvalidIdentifier);
    }
    if let Some(echo) = echo(dcrpc::response(data, 2, id)?)? {
        if !context.matches(echo, 1, 2, stream.id)?
            || VideoSource::parse(required(echo, 8)?)? != stream.source
        {
            return Err(MALFORMED);
        }
    }
    Ok(())
}

fn echo(operation: &[u8]) -> Result<Option<&[u8]>, Error> {
    let mut echoes = repeated(operation, 4);
    let first = echoes.next();
    if echoes.next().is_some() {
        Err(MALFORMED)
    } else {
        Ok(first)
    }
}

#[derive(Clone, Copy)]
pub struct Downstream<'a> {
    pub id: &'a str,
    pub descriptor: &'a [u8],
    pub device: Option<&'a str>,
    pub source: VideoSource,
    pub muted: bool,
    pub camera: bool,
    context: Context<'a>,
}

pub fn downstream<'a>(
    context: &Context<'a>,
    descriptor: &'a [u8],
) -> Result<Option<Downstream<'a>>, Error> {
    let Some(id) = downstream_id(context, descriptor, 2)? else {
        return Ok(None);
    };
    let camera = camera_flag(descriptor)?;
    let Ok(source) = required(descriptor, 8).and_then(VideoSource::parse) else {
        return Ok(None);
    };
    let muted = mute(descriptor)?;
    Ok(Some(Downstream {
        id,
        descriptor,
        device: device(descriptor),
        source,
        muted,
        camera,
        context: *context,
    }))
}

pub fn visit_video<'a>(
    data: &'a [u8],
    context: &Context<'a>,
    id: u64,
    mut visit: impl FnMut(Downstream<'a>),
) -> Result<(), Error> {
    let mut seen: [Option<(&str, VideoSource)>; MAX_STREAMS] = [None; MAX_STREAMS];
    let mut count = 0;
    for bytes in search_result(data, id)? {
        let Some(stream) = downstream(context, bytes)? else {
            continue;
        };
        if seen
            .iter()
            .flatten()
            .any(|&(id, source)| id == stream.id || source.shares_source(stream.source))
        {
            return Err(MALFORMED);
        }
        *seen.get_mut(count).ok_or(MALFORMED)? = Some((stream.id, stream.source));
        count += 1;
        visit(stream);
    }
    Ok(())
}

pub struct DeviceAudio<'a> {
    pub device: &'a str,
    pub muted: Option<bool>,
    pub ssrc: Option<u32>,
}

pub fn visit_device_audio<'a>(
    data: &'a [u8],
    context: &Context<'_>,
    id: u64,
    mut visit: impl FnMut(DeviceAudio<'a>),
) -> Result<(), Error> {
    for bytes in search_result(data, id)? {
        if downstream_id(context, bytes, 1)?.is_none() {
            continue;
        }
        let Some(device) = device(bytes) else {
            continue;
        };
        let muted = known_mute(bytes)?;
        let ssrc = required(bytes, 8)
            .and_then(VideoSource::parse)
            .ok()
            .filter(|source| source.retransmission == 0)
            .map(|source| source.primary);
        visit(DeviceAudio {
            device,
            muted,
            ssrc,
        });
    }
    Ok(())
}

pub fn remote_audio_muted(
    data: &[u8],
    context: &Context<'_>,
    id: u64,
) -> Result<Option<bool>, Error> {
    let mut only = None;
    let mut count = 0;
    for bytes in search_result(data, id)? {
        if downstream_id(context, bytes, 1)?.is_some() {
            only = Some(bytes);
            count += 1;
        }
    }
    if count == 1 {
        only.map(known_mute).transpose().map(Option::flatten)
    } else {
        Ok(None)
    }
}

fn search_result(data: &[u8], id: u64) -> Result<impl Iterator<Item = &[u8]>, Error> {
    let operation = dcrpc::response(data, 3, id)?;
    if repeated(operation, 2).take(MAX_STREAMS + 1).count() > MAX_STREAMS {
        return Err(MALFORMED);
    }
    Ok(repeated(operation, 2))
}

fn downstream_id<'a>(
    context: &Context<'_>,
    data: &'a [u8],
    kind: u64,
) -> Result<Option<&'a str>, Error> {
    if uint(data, 1)? != 1 {
        return Err(MALFORMED);
    }
    if uint(data, 2)? != kind {
        return Ok(None);
    }
    let id = dcrpc::text(data, 4)?;
    if !dcrpc::valid_id(id) || !context.matches(data, 1, kind, id)? {
        return Err(MALFORMED);
    }
    Ok(Some(id))
}

fn uint(data: &[u8], tag: u64) -> Result<u64, Error> {
    numeric(data, tag)?.ok_or(MALFORMED)
}

fn bool_value(value: u64) -> Result<bool, Error> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(MALFORMED),
    }
}

fn known_mute(data: &[u8]) -> Result<Option<bool>, Error> {
    match payload(data, 10)? {
        None => Ok(None),
        Some([]) => Ok(Some(false)),
        Some(value) => bool_value(uint(value, 1)?).map(Some),
    }
}

fn mute(data: &[u8]) -> Result<bool, Error> {
    Ok(known_mute(data)?.unwrap_or(false))
}

fn camera_flag(data: &[u8]) -> Result<bool, Error> {
    bool_value(numeric(data, 11)?.unwrap_or_default())
}

fn inherited(data: &[u8], tag: u64, expected: &str) -> Result<bool, Error> {
    Ok(match payload(data, tag)? {
        None | Some([]) => true,
        Some(value) => dcrpc::wire_text(value) == Some(expected),
    })
}

fn device(data: &[u8]) -> Option<&str> {
    let name = dcrpc::text(data, 6).ok()?;
    let rest = name.as_bytes().strip_prefix(b"spaces/")?;
    let split = rest.iter().position(|&byte| byte == b'/')?;
    let (space, device) = (
        rest.get(..split)?,
        rest.get(split..)?.strip_prefix(b"/devices/")?,
    );
    (resource_id(space) && resource_id(device)).then_some(name)
}

fn resource_id(value: &[u8]) -> bool {
    (1..=128).contains(&value.len())
        && value
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// A single active presentation wins. Otherwise a single camera can fill the slot.
pub fn preferred(streams: impl IntoIterator<Item = (bool, bool)>) -> Option<usize> {
    let (mut active_presentation, mut camera) = (None, None);
    let mut camera_count = 0;
    for (index, (is_camera, is_muted)) in streams.into_iter().enumerate() {
        if is_camera {
            camera = Some(index);
            camera_count += 1;
        } else if !is_muted && active_presentation.replace(index).is_some() {
            return None;
        }
    }
    active_presentation.or(if camera_count == 1 { camera } else { None })
}
