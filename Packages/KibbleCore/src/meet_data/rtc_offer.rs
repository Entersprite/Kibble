use super::{
    MALFORMED, atom, credential, decimal, fingerprint, lines, tokens, trim_spaces, unsigned,
    valid_sdp,
};
use crate::meet_data::{
    Error,
    Value::{Bytes, Message, Number},
    emit, message_head, message_len, payload_len,
};

const APPLICATION: &[u8] = b"m=application 9 UDP/DTLS/SCTP webrtc-datachannel";
pub(super) const TRANSPORT_FIELDS: [&[u8]; 4] = [
    b"a=ice-ufrag:",
    b"a=ice-pwd:",
    b"a=fingerprint:",
    b"a=setup:",
];

#[derive(Clone, Copy)]
pub(super) struct Codec<'a> {
    pub payload: u64,
    pub name: &'a [u8],
}

pub struct AudioOffer<'a> {
    pub audio: &'a [u8],
    pub(super) mid: &'a [u8],
    pub data_mid: Option<&'a [u8]>,
    codecs: [Option<Codec<'a>>; 128],
    fingerprint: &'a [u8],
    ufrag: &'a [u8],
    password: &'a [u8],
}

pub fn parse_offer(sdp: &[u8], collections: bool) -> Result<AudioOffer<'_>, Error> {
    if !valid_sdp(sdp) {
        return Err(MALFORMED);
    }
    let mut sections = lines(sdp).filter(|line| line.starts_with(b"m="));
    let media = sections
        .next()
        .filter(|line| line.starts_with(b"m=audio "))
        .ok_or(MALFORMED)?;
    let application = sections.next();
    if collections != application.is_some() || sections.next().is_some() {
        return Err(MALFORMED);
    }
    let media_start = media.as_ptr() as usize - sdp.as_ptr() as usize;
    let session = sdp.get(..media_start).ok_or(MALFORMED)?;
    let (audio, data) = if let Some(application) = application {
        let start = application.as_ptr() as usize - sdp.as_ptr() as usize;
        let (audio, data) = sdp.split_at_checked(start).ok_or(MALFORMED)?;
        (audio, Some(data))
    } else {
        (sdp, None)
    };
    let mid = single(b"a=mid:", audio)?;
    let data_mid = data
        .map(|data| bundled_mid(session, audio, data, mid))
        .transpose()?;
    let digest = single(b"a=fingerprint:", audio)?
        .strip_prefix(b"sha-256 ")
        .ok_or(MALFORMED)?;
    if !fingerprint(digest) || single(b"a=setup:", audio)? != b"actpass" || !atom(mid) {
        return Err(MALFORMED);
    }
    let ufrag = single(b"a=ice-ufrag:", audio)?;
    let password = single(b"a=ice-pwd:", audio)?;
    if !credential(ufrag, 4) || !credential(password, 22) {
        return Err(MALFORMED);
    }
    let mut advertised = [false; 128];
    for payload in tokens(media, b' ').skip(3).filter_map(unsigned) {
        if let Some(slot) = usize::try_from(payload)
            .ok()
            .and_then(|index| advertised.get_mut(index))
        {
            *slot = true;
        }
    }
    let mut codecs = [None; 128];
    let mut has_opus = false;
    for value in lines(audio).filter_map(|line| line.strip_prefix(b"a=rtpmap:")) {
        let codec = parse_codec(value)?;
        let slot = codecs.get_mut(codec.payload as usize).ok_or(MALFORMED)?;
        if slot.replace(codec).is_some()
            || !advertised
                .get(codec.payload as usize)
                .copied()
                .unwrap_or(false)
        {
            return Err(MALFORMED);
        }
        has_opus |= codec.name.eq_ignore_ascii_case(b"opus");
    }
    if !has_opus {
        return Err(MALFORMED);
    }
    Ok(AudioOffer {
        audio,
        mid,
        data_mid,
        codecs,
        fingerprint: digest,
        ufrag,
        password,
    })
}

pub(super) fn single<'a>(prefix: &[u8], section: &'a [u8]) -> Result<&'a [u8], Error> {
    single_in(prefix, lines(section))
}

pub(super) fn single_in<'a>(
    prefix: &[u8],
    lines: impl Iterator<Item = &'a [u8]>,
) -> Result<&'a [u8], Error> {
    let mut values = lines.filter_map(|line| line.strip_prefix(prefix));
    let value = values
        .next()
        .filter(|value| !value.is_empty())
        .ok_or(MALFORMED)?;
    if values.next().is_some() {
        return Err(MALFORMED);
    }
    Ok(value)
}

fn bundled_mid<'a>(
    session: &[u8],
    audio: &[u8],
    data: &'a [u8],
    audio_mid: &[u8],
) -> Result<&'a [u8], Error> {
    if lines(data).next() != Some(APPLICATION) || single(b"a=sctp-port:", data)? != b"5000" {
        return Err(MALFORMED);
    }
    let mid = single(b"a=mid:", data)?;
    if !atom(mid)
        || mid == audio_mid
        || !tokens(single(b"a=group:BUNDLE ", session)?, b' ').eq([audio_mid, mid])
    {
        return Err(MALFORMED);
    }
    for prefix in TRANSPORT_FIELDS {
        let scope = if lines(data).any(|line| line.starts_with(prefix)) {
            data
        } else {
            session
        };
        if single(prefix, scope)? != single(prefix, audio)? {
            return Err(MALFORMED);
        }
    }
    Ok(mid)
}

fn parse_codec(value: &[u8]) -> Result<Codec<'_>, Error> {
    let mut parts = tokens(value, b' ');
    let payload = parts
        .next()
        .and_then(unsigned)
        .filter(|&payload| payload <= 127)
        .ok_or(MALFORMED)?;
    let mut encoding = tokens(parts.next().ok_or(MALFORMED)?, b'/');
    let name = encoding.next().ok_or(MALFORMED)?;
    if !(name.eq_ignore_ascii_case(b"opus") || name.eq_ignore_ascii_case(b"red"))
        || encoding.next().and_then(unsigned) != Some(48_000)
        || encoding.next().and_then(unsigned) != Some(2)
        || encoding.next().is_some()
        || parts.next().is_some()
    {
        return Err(MALFORMED);
    }
    Ok(Codec { payload, name })
}

impl<'a> AudioOffer<'a> {
    pub(super) fn codec(&self, payload: u64) -> Option<Codec<'a>> {
        self.codecs
            .get(usize::try_from(payload).ok()?)
            .copied()
            .flatten()
    }

    pub fn write_configuration(
        &self,
        suite: u8,
        stream_control: bool,
        mut write: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        if !(1..=3).contains(&suite) || (stream_control && self.data_mid.is_none()) {
            return Err(Error::InvalidIdentifier);
        }
        let digest = [Bytes(1, b"sha-256"), Bytes(2, self.fingerprint)];
        // The offered role and choice of cipher are independent of the default DTLS selector.
        emit(
            &[
                Message(
                    1,
                    &[
                        Message(1, &digest),
                        Number(2, 3),
                        Number(3, u64::from(suite)),
                        Number(5, 1),
                    ],
                ),
                Message(2, &[Bytes(3, self.ufrag), Bytes(4, self.password)]),
            ],
            &mut write,
        );
        for value in lines(self.audio).filter_map(|line| line.strip_prefix(b"a=rtpmap:")) {
            let codec = parse_codec(value)?;
            self.write_codec(codec, &mut write);
        }
        for value in lines(self.audio).filter_map(|line| line.strip_prefix(b"a=extmap:")) {
            let mut parts = tokens(value, b' ');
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
                        &[Number(1, id), Bytes(2, uri), Number(3, 1), Number(4, 1)],
                    )],
                    &mut write,
                );
            }
        }
        if self.data_mid.is_some() {
            emit(&[Message(8, &[Number(1, 1), Number(2, 1)])], &mut write);
        }
        if stream_control {
            emit(
                &[Message(
                    17,
                    &[Bytes(1, b"dcrpc"), Number(2, 1), Number(4, 1), Number(7, 1)],
                )],
                &mut write,
            );
        }
        emit(&[Number(36, 2)], &mut write);
        Ok(())
    }

    fn write_codec(&self, codec: Codec<'_>, write: &mut impl FnMut(&[u8])) {
        let fields = [
            Number(1, codec.payload),
            Bytes(2, codec.name),
            Number(3, 1),
            Number(4, 48_000),
            Number(5, 2),
        ];
        let mut formats_len = 0;
        decimal(codec.payload, &mut |payload| {
            formats_len = parameters(self.audio, payload)
                .map(|(key, value)| message_len(6, payload_len(&[Bytes(1, key), Bytes(2, value)])))
                .sum();
        });
        message_head(3, payload_len(&fields) + formats_len, write);
        emit(&fields, write);
        decimal(codec.payload, &mut |payload| {
            for (key, value) in parameters(self.audio, payload) {
                emit(&[Message(6, &[Bytes(1, key), Bytes(2, value)])], write);
            }
        });
    }
}

fn parameters<'a>(
    audio: &'a [u8],
    payload: &'a [u8],
) -> impl Iterator<Item = (&'a [u8], &'a [u8])> {
    lines(audio)
        .filter_map(move |line| {
            line.strip_prefix(b"a=fmtp:")?
                .strip_prefix(payload)?
                .strip_prefix(b" ")
        })
        .flat_map(|format| tokens(format, b';'))
        .map(|parameter| {
            let mut pair = trim_spaces(parameter).splitn(2, |&byte| byte == b'=');
            let first = pair.next().unwrap_or_default();
            match pair.next() {
                Some(value) => (first, value),
                None => (&[][..], first),
            }
        })
}
