use super::answer::{AnswerError, AudioAnswer, text, uint, write_header};
use super::offer::AudioOffer;
use super::video::{Codecs, Kind, Section, VideoCodec, VideoOffer, has_line};
use super::{MALFORMED, VideoSource, atom, decimal, lines};
use crate::meet_data::{Error, present, repeated};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoAnswerError {
    Audio(AnswerError),
    Malformed,
}

impl From<AnswerError> for VideoAnswerError {
    fn from(error: AnswerError) -> Self {
        Self::Audio(error)
    }
}

impl From<Error> for VideoAnswerError {
    fn from(_: Error) -> Self {
        Self::Malformed
    }
}

pub fn write_video_answer(
    offer: &VideoOffer<'_>,
    audio: &AudioOffer<'_>,
    data: &[u8],
    sources: &[VideoSource],
    mut write: impl FnMut(&[u8]),
) -> Result<(), VideoAnswerError> {
    if sources.len() > usize::from(offer.receiving_capacity) || !unique_sources(sources) {
        return Err(VideoAnswerError::Malformed);
    }
    let mut sections = offer.sections();
    let first = sections.next().ok_or(MALFORMED)?;
    if audio.mid != first.mid {
        return Err(VideoAnswerError::Malformed);
    }
    let answer = AudioAnswer::new(audio, data)?;
    write_header(offer.sections().map(|section| section.mid), &mut write);
    let direction: &[u8] = if has_line(first.sdp, b"a=recvonly") {
        b"sendonly"
    } else if has_line(first.sdp, b"a=inactive") {
        b"inactive"
    } else {
        b"sendrecv"
    };
    // Report the audio failure first, as the platform did before video conversion.
    answer.write_audio(direction, &mut write)?;
    let codecs = accepted_codecs(offer, data)?;
    let mut receiver = 0;
    for section in sections {
        match section.kind {
            Kind::Application => {
                if audio.data_mid != Some(section.mid) {
                    return Err(VideoAnswerError::Malformed);
                }
                answer.write_application(section.mid, &mut write)?;
            }
            Kind::Camera | Kind::Receive => {
                let source = if section.kind == Kind::Receive {
                    receiver += 1;
                    sources
                        .get(receiver - 1)
                        .copied()
                        .filter(|value| value.primary != 0)
                } else {
                    None
                };
                write_section(section, &codecs, &answer, &mut write)?;
                write_extensions(offer.camera.sdp, section.sdp, data, &mut write)?;
                if let Some(source) = source {
                    write_source(source, receiver, &mut write);
                }
            }
            Kind::Audio => return Err(VideoAnswerError::Malformed),
        }
    }
    Ok(())
}

fn unique_sources(sources: &[VideoSource]) -> bool {
    for (index, source) in sources.iter().copied().enumerate() {
        if source.primary == 0 && source.retransmission == 0 {
            continue;
        }
        if !source.valid() {
            return false;
        }
        let Some(previous) = sources.get(..index) else {
            return false;
        };
        for value in [source.primary, source.retransmission] {
            if value != 0
                && previous
                    .iter()
                    .any(|item| item.primary == value || item.retransmission == value)
            {
                return false;
            }
        }
    }
    true
}

fn accepted_codecs<'a>(offer: &VideoOffer<'a>, data: &[u8]) -> Result<Codecs<'a>, Error> {
    let mut accepted: Codecs<'a> = [None; 2];
    let mut count = 0;
    let mut primary = None;
    let mut rtx = None;
    for entry in repeated(data, 4) {
        if uint(entry, 3)? != 2 {
            continue;
        }
        let payload = uint(entry, 1)?;
        let Some(codec) = offer
            .codecs
            .iter()
            .flatten()
            .find(|value| value.payload == payload)
        else {
            continue;
        };
        if !text(entry, 2)?.eq_ignore_ascii_case(codec.name)
            || uint(entry, 4)? != 90_000
            || uint(entry, 5)? != 1
            || (present(entry, 7) && uint(entry, 7)? != 0)
        {
            continue;
        }
        let mut parameters = repeated(entry, 6);
        if let Some(apt) = codec.apt {
            let parameter = parameters.next().ok_or(MALFORMED)?;
            let mut listed = false;
            decimal(apt, &mut |value| listed = text(parameter, 2) == Ok(value));
            if !listed
                || text(parameter, 1)? != b"apt"
                || parameters.next().is_some()
                || rtx.replace(apt).is_some()
            {
                return Err(MALFORMED);
            }
        } else if parameters.next().is_some() || primary.replace(payload).is_some() {
            return Err(MALFORMED);
        }
        *accepted.get_mut(count).ok_or(MALFORMED)? = Some(*codec);
        count += 1;
    }
    if primary.is_none() || (rtx.is_some() && rtx != primary) {
        return Err(MALFORMED);
    }
    Ok(accepted)
}

fn write_section(
    section: Section<'_>,
    accepted: &Codecs<'_>,
    answer: &AudioAnswer<'_>,
    write: &mut impl FnMut(&[u8]),
) -> Result<(), AnswerError> {
    write(b"m=video 9 UDP/TLS/RTP/SAVPF");
    for codec in accepted.iter().flatten() {
        write(b" ");
        decimal(codec.payload, write);
    }
    write(b"\r\nc=IN IP4 0.0.0.0\r\na=mid:");
    write(section.mid);
    write(if section.kind == Kind::Camera {
        b"\r\na=recvonly"
    } else {
        b"\r\na=sendonly"
    });
    write(b"\r\na=rtcp-mux\r\na=rtcp-rsize\r\n");
    answer.write_transport(write)?;
    for codec in accepted.iter().flatten() {
        write_codec(*codec, section.sdp, write);
    }
    Ok(())
}

fn write_codec(codec: VideoCodec<'_>, section: &[u8], write: &mut impl FnMut(&[u8])) {
    decimal(codec.payload, &mut |payload| {
        write(b"a=rtpmap:");
        write(payload);
        write(b" ");
        write(codec.name);
        write(b"/90000\r\n");
        if let Some(apt) = codec.apt {
            write(b"a=fmtp:");
            write(payload);
            write(b" apt=");
            decimal(apt, write);
            write(b"\r\n");
        } else {
            for value in [
                b"goog-remb".as_slice(),
                b"transport-cc",
                b"ccm fir",
                b"nack",
            ] {
                if has_numbered_line(section, b"a=rtcp-fb:", payload, value) {
                    write(b"a=rtcp-fb:");
                    write(payload);
                    write(b" ");
                    write(value);
                    write(b"\r\n");
                }
            }
        }
    });
}

fn has_numbered_line(sdp: &[u8], prefix: &[u8], number: &[u8], value: &[u8]) -> bool {
    lines(sdp).any(|line| {
        line.strip_prefix(prefix)
            .and_then(|line| line.strip_prefix(number))
            .and_then(|line| line.strip_prefix(b" "))
            == Some(value)
    })
}

fn write_extensions(
    camera: &[u8],
    section: &[u8],
    data: &[u8],
    write: &mut impl FnMut(&[u8]),
) -> Result<(), Error> {
    for field in repeated(data, 5) {
        if uint(field, 3)? != 2 || uint(field, 4)? != 1 {
            continue;
        }
        let id = uint(field, 1)?;
        let uri = text(field, 2)?;
        if !(1..=255).contains(&id) || !atom(uri) {
            return Err(MALFORMED);
        }
        decimal(id, &mut |id| {
            if has_numbered_line(camera, b"a=extmap:", id, uri)
                && has_numbered_line(section, b"a=extmap:", id, uri)
            {
                write(b"a=extmap:");
                write(id);
                write(b" ");
                write(uri);
                write(b"\r\n");
            }
        });
    }
    Ok(())
}

fn track_name(name: &[u8], receiver: usize, write: &mut impl FnMut(&[u8])) {
    write(name);
    if receiver > 1 {
        write(b"-");
        decimal(receiver as u64, write);
    }
}

fn write_source(source: VideoSource, receiver: usize, write: &mut impl FnMut(&[u8])) {
    let stream = b"kibble-remote";
    let track = b"video";
    write(b"a=msid:");
    track_name(stream, receiver, write);
    write(b" ");
    track_name(track, receiver, write);
    write(b"\r\n");
    for value in [source.primary, source.retransmission]
        .into_iter()
        .filter(|&value| value != 0)
    {
        decimal(u64::from(value), &mut |value| {
            write(b"a=ssrc:");
            write(value);
            write(b" cname:");
            track_name(stream, receiver, write);
            write(b"\r\na=ssrc:");
            write(value);
            write(b" msid:");
            track_name(stream, receiver, write);
            write(b" ");
            track_name(track, receiver, write);
            write(b"\r\n");
        });
    }
    if source.retransmission != 0 {
        write(b"a=ssrc-group:FID ");
        decimal(u64::from(source.primary), write);
        write(b" ");
        decimal(u64::from(source.retransmission), write);
        write(b"\r\n");
    }
}
