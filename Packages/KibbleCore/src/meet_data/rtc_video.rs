use super::offer::{TRANSPORT_FIELDS, single, single_in};
use super::{MALFORMED, atom, decimal, lines, tokens, unsigned, valid_sdp};
use crate::meet_data::video_source::VideoSource;
use crate::meet_data::{
    Error,
    Value::{Bytes, Message, Number},
    emit, message_head, payload_len,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Audio,
    Camera,
    Receive,
    Application,
}

#[derive(Clone, Copy)]
pub(super) struct Section<'a> {
    pub kind: Kind,
    pub sdp: &'a [u8],
    pub mid: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct VideoCodec<'a> {
    pub payload: u64,
    pub name: &'a [u8],
    pub apt: Option<u64>,
}

pub(super) type Codecs<'a> = [Option<VideoCodec<'a>>; 2];

pub struct VideoOffer<'a> {
    session: &'a [u8],
    layout: [Option<Section<'a>>; 11],
    audio: Section<'a>,
    application: Section<'a>,
    pub(super) camera: Section<'a>,
    pub(super) codecs: Codecs<'a>,
    pub source: VideoSource,
    pub receiving_capacity: u8,
}

pub fn parse_video_offer(sdp: &[u8]) -> Result<VideoOffer<'_>, Error> {
    if !valid_sdp(sdp) {
        return Err(MALFORMED);
    }
    let mut boundaries = lines(sdp)
        .filter(|line| line.starts_with(b"m="))
        .map(|line| line.as_ptr() as usize - sdp.as_ptr() as usize)
        .peekable();
    let session = sdp
        .get(..*boundaries.peek().ok_or(MALFORMED)?)
        .ok_or(MALFORMED)?;
    let bundle = single(b"a=group:BUNDLE ", session)?;
    let mut mids = tokens(bundle, b' ');
    let mut layout: [Option<Section<'_>>; 11] = [None; 11];
    let mut receiving_capacity = 0;
    let (mut audio, mut camera, mut application) = (None, None, None);
    let mut index = 0;
    while let Some(start) = boundaries.next() {
        let end = boundaries.peek().copied().unwrap_or(sdp.len());
        let section = sdp.get(start..end).ok_or(MALFORMED)?;
        let media = lines(section).next().ok_or(MALFORMED)?;
        let mid = single(b"a=mid:", section)?;
        if !atom(mid)
            || mids.next() != Some(mid)
            || layout.iter().flatten().any(|item| item.mid == mid)
        {
            return Err(MALFORMED);
        }
        let kind = if index == 0 && media.starts_with(b"m=audio ") {
            Kind::Audio
        } else if media.starts_with(b"m=application ") && application.is_none() {
            Kind::Application
        } else if media.starts_with(b"m=video ") && camera.is_none() {
            Kind::Camera
        } else if media.starts_with(b"m=video ") && receiving_capacity < 8 {
            Kind::Receive
        } else {
            return Err(MALFORMED);
        };
        let section = Section {
            kind,
            sdp: section,
            mid,
        };
        *layout.get_mut(index).ok_or(MALFORMED)? = Some(section);
        index += 1;
        match kind {
            Kind::Audio => audio = Some(section),
            Kind::Application => application = Some(section),
            Kind::Camera => camera = Some(section),
            Kind::Receive => receiving_capacity += 1,
        }
    }

    let (Some(audio), Some(camera), Some(application)) = (audio, camera, application) else {
        return Err(MALFORMED);
    };
    if receiving_capacity == 0 || mids.next().is_some() {
        return Err(MALFORMED);
    }
    let source = sender(camera.sdp)?;
    let codecs = parse_codecs(camera.sdp)?;
    validate_video_sections(&layout, session, audio.sdp, codecs)?;
    Ok(VideoOffer {
        session,
        layout,
        audio,
        application,
        camera,
        codecs,
        source,
        receiving_capacity,
    })
}

fn validate_video_sections(
    layout: &[Option<Section<'_>>],
    session: &[u8],
    audio: &[u8],
    codecs: Codecs<'_>,
) -> Result<(), Error> {
    let video_sections = || {
        layout
            .iter()
            .flatten()
            .filter(|section| matches!(section.kind, Kind::Camera | Kind::Receive))
    };
    for section in video_sections() {
        if section.kind == Kind::Camera {
            if !has_line(section.sdp, b"a=sendrecv") {
                return Err(MALFORMED);
            }
        } else if !has_line(section.sdp, b"a=recvonly")
            || lines(section.sdp).any(|line| line.starts_with(b"a=ssrc:"))
            || parse_codecs(section.sdp)? != codecs
        {
            return Err(MALFORMED);
        }
    }
    for prefix in TRANSPORT_FIELDS {
        let expected = single_in(prefix, lines(session).chain(lines(audio)))?;
        for section in video_sections() {
            let scope = if lines(section.sdp).any(|line| line.starts_with(prefix)) {
                section.sdp
            } else {
                session
            };
            if single(prefix, scope)? != expected {
                return Err(MALFORMED);
            }
        }
    }
    Ok(())
}

pub(super) fn has_line(section: &[u8], target: &[u8]) -> bool {
    lines(section).any(|line| line == target)
}

fn parse_codecs(sdp: &[u8]) -> Result<Codecs<'_>, Error> {
    let mut codecs: Codecs<'_> = [None; 2];
    let mut seen = 0u128;
    let (mut primary, mut retransmits) = (None, None);
    for (index, line) in lines(sdp)
        .filter_map(|line| line.strip_prefix(b"a=rtpmap:"))
        .enumerate()
    {
        let slot = codecs.get_mut(index).ok_or(MALFORMED)?;
        let codec = parse_codec(line, sdp)?;
        let bit = 1u128 << codec.payload;
        if seen & bit != 0 {
            return Err(MALFORMED);
        }
        seen |= bit;
        let duplicate = if let Some(apt) = codec.apt {
            retransmits.replace(apt).is_some()
        } else {
            primary.replace(codec.payload).is_some()
        };
        if duplicate {
            return Err(MALFORMED);
        }
        *slot = Some(codec);
    }
    if primary.is_none() || (retransmits.is_some() && retransmits != primary) {
        return Err(MALFORMED);
    }

    let media = lines(sdp).next().ok_or(MALFORMED)?;
    let mut advertised = 0u128;
    for value in tokens(media, b' ').skip(3).filter_map(unsigned) {
        if value > 127 {
            return Err(MALFORMED);
        }
        advertised |= 1u128 << value;
    }
    if advertised != seen {
        return Err(MALFORMED);
    }
    Ok(codecs)
}

fn parse_codec<'a>(value: &'a [u8], sdp: &'a [u8]) -> Result<VideoCodec<'a>, Error> {
    let mut parts = tokens(value, b' ');
    let payload = parts
        .next()
        .and_then(unsigned)
        .filter(|&value| value <= 127)
        .ok_or(MALFORMED)?;
    let mut encoding = tokens(parts.next().ok_or(MALFORMED)?, b'/');
    let name = encoding.next().ok_or(MALFORMED)?;
    if encoding.next() != Some(b"90000") || encoding.next().is_some() || parts.next().is_some() {
        return Err(MALFORMED);
    }
    let apt = if name.eq_ignore_ascii_case(b"vp8") {
        None
    } else if name.eq_ignore_ascii_case(b"rtx") {
        let mut payload_apt = Err(MALFORMED);
        decimal(payload, &mut |payload| {
            let matches =
                lines(sdp).filter_map(|line| line.strip_prefix(b"a=fmtp:")?.strip_prefix(payload));
            payload_apt =
                single_in(b" apt=", matches).and_then(|value| unsigned(value).ok_or(MALFORMED));
        });
        Some(payload_apt?)
    } else {
        return Err(MALFORMED);
    };
    Ok(VideoCodec { payload, name, apt })
}

fn ssrc(value: &[u8]) -> Result<u32, Error> {
    unsigned(value)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|&number| number != 0)
        .ok_or(MALFORMED)
}

fn sender(sdp: &[u8]) -> Result<VideoSource, Error> {
    let mut first = None;
    let mut second = None;
    for entry in lines(sdp).filter_map(|line| line.strip_prefix(b"a=ssrc:")) {
        let value = ssrc(tokens(entry, b' ').next().ok_or(MALFORMED)?)?;
        if first == Some(value) || second == Some(value) {
            continue;
        }
        if first.is_none() {
            first = Some(value);
        } else if second.replace(value).is_some() {
            return Err(MALFORMED);
        }
    }
    let mut groups = lines(sdp).filter_map(|line| line.strip_prefix(b"a=ssrc-group:"));
    match (first, second, groups.next()) {
        (Some(primary), None, None) => Ok(VideoSource {
            primary,
            retransmission: 0,
        }),
        (Some(first), Some(second), Some(group)) if groups.next().is_none() => {
            let mut parts = tokens(group, b' ');
            if parts.next() != Some(b"FID") {
                return Err(MALFORMED);
            }
            let primary = ssrc(parts.next().ok_or(MALFORMED)?)?;
            let retransmission = ssrc(parts.next().ok_or(MALFORMED)?)?;
            if parts.next().is_some()
                || !((primary == first && retransmission == second)
                    || (primary == second && retransmission == first))
            {
                return Err(MALFORMED);
            }
            Ok(VideoSource {
                primary,
                retransmission,
            })
        }
        _ => Err(MALFORMED),
    }
}

impl<'a> VideoOffer<'a> {
    pub(super) fn sections(&self) -> impl Iterator<Item = Section<'a>> + '_ {
        self.layout.iter().flatten().copied()
    }

    /// The audio and SCTP sections use the same converter as an audio-only peer.
    pub fn write_audio_sdp(&self, mut write: impl FnMut(&[u8])) {
        for line in lines(self.session) {
            if line.starts_with(b"a=group:BUNDLE ") {
                write(b"a=group:BUNDLE ");
                write(self.audio.mid);
                write(b" ");
                write(self.application.mid);
            } else {
                write(line);
            }
            write(b"\r\n");
        }
        for line in lines(self.audio.sdp).chain(lines(self.application.sdp)) {
            write(line);
            write(b"\r\n");
        }
    }

    /// Append the video-specific Meet fields after the audio configuration.
    pub fn write_configuration(&self, mut write: impl FnMut(&[u8])) {
        for codec in self.codecs.iter().flatten() {
            let VideoCodec { payload, name, apt } = *codec;
            let fields = [
                Number(1, payload),
                Bytes(2, name),
                Number(3, 2),
                Number(4, 90_000),
                Number(5, 1),
            ];
            if let Some(apt) = apt {
                decimal(apt, &mut |value| {
                    let parameters = [Bytes(1, b"apt"), Bytes(2, value)];
                    let extra = [Message(6, &parameters)];
                    message_head(3, payload_len(&fields) + payload_len(&extra), &mut write);
                    emit(&fields, &mut write);
                    emit(&extra, &mut write);
                });
            } else {
                emit(&[Message(3, &fields)], &mut write);
            }
        }
        for line in lines(self.camera.sdp).filter_map(|line| line.strip_prefix(b"a=extmap:")) {
            let mut parts = tokens(line, b' ');
            let Some(id @ 1..=255) = parts.next().and_then(unsigned) else {
                continue;
            };
            let Some(uri) = parts.next().filter(|uri| atom(uri)) else {
                continue;
            };
            if parts.next().is_none() {
                emit(
                    &[Message(
                        4,
                        &[Number(1, id), Bytes(2, uri), Number(3, 2), Number(4, 1)],
                    )],
                    &mut write,
                );
            }
        }
    }
}
