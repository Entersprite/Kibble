use super::offer::{AudioOffer, Codec};
use super::{MALFORMED, atom, decimal, fingerprint, lines, remote_credential};
use crate::meet_data::{Error, numeric, repeated, required, utf8, valid};

/// Fixed platform diagnostics. The failing server value never crosses the ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AnswerError {
    Configuration = 1,
    Dtls,
    Ice,
    Codecs,
    Extensions,
    Candidates,
}

struct Transport<'a> {
    digest: &'a [u8],
    active: bool,
    ufrag: &'a [u8],
    password: &'a [u8],
}

pub fn write_answer(
    offer: &AudioOffer<'_>,
    data: &[u8],
    mut write: impl FnMut(&[u8]),
) -> Result<(), AnswerError> {
    let answer = AudioAnswer::new(offer, data)?;
    write_header(
        core::iter::once(offer.mid).chain(offer.data_mid),
        &mut write,
    );
    answer.write_audio(b"sendrecv", &mut write)?;
    if let Some(mid) = offer.data_mid {
        answer.write_application(mid, &mut write)?;
    }
    Ok(())
}

pub(super) fn write_header<'a>(
    mids: impl Iterator<Item = &'a [u8]>,
    write: &mut impl FnMut(&[u8]),
) {
    write(b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE");
    for mid in mids {
        write(b" ");
        write(mid);
    }
    write(b"\r\na=ice-lite\r\na=msid-semantic: WMS *\r\n");
}

pub(super) struct AudioAnswer<'a> {
    offer: &'a AudioOffer<'a>,
    data: &'a [u8],
    transport: Transport<'a>,
    accepted: [Accepted<'a>; 128],
}

impl<'a> AudioAnswer<'a> {
    pub(super) fn new(offer: &'a AudioOffer<'a>, data: &'a [u8]) -> Result<Self, AnswerError> {
        valid(data).map_err(|_| AnswerError::Configuration)?;
        let transport = transport(data)?;
        let mut accepted = [None; 128];
        accepted_codecs(offer, data, &mut accepted).map_err(|_| AnswerError::Codecs)?;
        Ok(Self {
            offer,
            data,
            transport,
            accepted,
        })
    }

    pub(super) fn write_audio(
        &self,
        direction: &[u8],
        write: &mut impl FnMut(&[u8]),
    ) -> Result<(), AnswerError> {
        write(b"m=audio 9 UDP/TLS/RTP/SAVPF");
        for (codec, _) in self.accepted.iter().flatten() {
            write(b" ");
            decimal(codec.payload, write);
        }
        write(b"\r\nc=IN IP4 0.0.0.0\r\na=mid:");
        write(self.offer.mid);
        write(b"\r\na=");
        write(direction);
        write(b"\r\na=rtcp-mux\r\n");
        self.transport.write(write);
        for (codec, server) in self.accepted.iter().flatten() {
            write_codec(*codec, server, write).map_err(|_| AnswerError::Codecs)?;
        }
        write_extensions(self.offer, self.data, write).map_err(|_| AnswerError::Extensions)?;
        write_candidates(self.data, write).map_err(|_| AnswerError::Candidates)
    }

    pub(super) fn write_application(
        &self,
        mid: &[u8],
        write: &mut impl FnMut(&[u8]),
    ) -> Result<(), AnswerError> {
        write(b"m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:");
        write(mid);
        write(b"\r\na=sendrecv\r\na=sctp-port:5000\r\n");
        self.write_transport(write)
    }

    pub(super) fn write_transport(&self, write: &mut impl FnMut(&[u8])) -> Result<(), AnswerError> {
        self.transport.write(write);
        write_candidates(self.data, write).map_err(|_| AnswerError::Candidates)
    }
}

pub(super) fn uint(data: &[u8], tag: u64) -> Result<u64, Error> {
    numeric(data, tag)?.ok_or(MALFORMED)
}

pub(super) fn text(data: &[u8], tag: u64) -> Result<&[u8], Error> {
    let bytes = without_bom(required(data, tag)?);
    if bytes.is_empty()
        || bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0))
        || utf8(bytes).is_none()
    {
        return Err(MALFORMED);
    }
    Ok(bytes)
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

fn dtls(data: &[u8]) -> Result<(&[u8], bool), Error> {
    let dtls = required(data, 1)?;
    let certificate = required(dtls, 1)?;
    let digest = text(certificate, 2)?;
    let role = uint(dtls, 2)?;
    if text(certificate, 1)? != b"sha-256" || !fingerprint(digest) || !matches!(role, 1 | 2) {
        return Err(MALFORMED);
    }
    Ok((digest, role == 1))
}

fn stun(data: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let stun = required(data, 2)?;
    let ufrag = text(stun, 3)?;
    let password = text(stun, 4)?;
    if !remote_credential(ufrag, 4) || !remote_credential(password, 22) {
        return Err(MALFORMED);
    }
    Ok((ufrag, password))
}

fn transport(data: &[u8]) -> Result<Transport<'_>, AnswerError> {
    let (digest, active) = dtls(data).map_err(|_| AnswerError::Dtls)?;
    let (ufrag, password) = stun(data).map_err(|_| AnswerError::Ice)?;
    Ok(Transport {
        digest,
        active,
        ufrag,
        password,
    })
}

impl Transport<'_> {
    fn write(&self, write: &mut impl FnMut(&[u8])) {
        write(b"a=ice-ufrag:");
        write(self.ufrag);
        write(b"\r\na=ice-pwd:");
        write(self.password);
        write(b"\r\na=fingerprint:sha-256 ");
        write(self.digest);
        write(if self.active {
            b"\r\na=setup:active\r\n"
        } else {
            b"\r\na=setup:passive\r\n"
        });
    }
}

type Accepted<'a> = Option<(Codec<'a>, &'a [u8])>;

fn accepted_codecs<'a>(
    offer: &AudioOffer<'a>,
    data: &'a [u8],
    accepted: &mut [Accepted<'a>; 128],
) -> Result<(), Error> {
    let mut count = 0;
    let mut seen = 0u128;
    for server in repeated(data, 4) {
        if uint(server, 3)? != 1 {
            continue;
        }
        let Some(codec) = offer.codec(uint(server, 1)?) else {
            continue;
        };
        if !text(server, 2)?.eq_ignore_ascii_case(codec.name)
            || uint(server, 4)? != 48_000
            || uint(server, 5)? != 2
        {
            continue;
        }
        let bit = 1u128 << codec.payload;
        if seen & bit != 0 {
            return Err(MALFORMED);
        }
        seen |= bit;
        *accepted.get_mut(count).ok_or(MALFORMED)? = Some((codec, server));
        count += 1;
    }
    if count == 0 {
        return Err(MALFORMED);
    }
    Ok(())
}

fn write_codec(
    codec: Codec<'_>,
    server: &[u8],
    write: &mut impl FnMut(&[u8]),
) -> Result<(), Error> {
    write(b"a=rtpmap:");
    decimal(codec.payload, write);
    write(b" ");
    write(codec.name);
    write(b"/48000/2\r\n");
    let mut parameters = repeated(server, 6).peekable();
    if parameters.peek().is_none() {
        return Ok(());
    }
    write(b"a=fmtp:");
    decimal(codec.payload, write);
    write(b" ");
    for (index, entry) in parameters.enumerate() {
        let key = without_bom(required(entry, 1)?);
        let value = text(entry, 2)?;
        if (!key.is_empty() && !atom(key)) || !atom(value) {
            return Err(MALFORMED);
        }
        if index > 0 {
            write(b";");
        }
        if !key.is_empty() {
            write(key);
            write(b"=");
        }
        write(value);
    }
    write(b"\r\n");
    Ok(())
}

fn write_extensions(
    offer: &AudioOffer<'_>,
    data: &[u8],
    write: &mut impl FnMut(&[u8]),
) -> Result<(), Error> {
    for field in repeated(data, 5) {
        if uint(field, 3)? != 1 || uint(field, 4)? != 1 {
            continue;
        }
        let id = uint(field, 1)?;
        let uri = text(field, 2)?;
        if !(1..=255).contains(&id) || !atom(uri) {
            continue;
        }
        decimal(id, &mut |id| {
            // Match the full offered line, with the canonical decimal ID.
            if lines(offer.audio).any(|line| {
                line.strip_prefix(b"a=extmap:")
                    .and_then(|line| line.strip_prefix(id))
                    .and_then(|line| line.strip_prefix(b" "))
                    == Some(uri)
            }) {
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

fn write_candidates(data: &[u8], write: &mut impl FnMut(&[u8])) -> Result<(), Error> {
    let mut any = false;
    for (index, field) in repeated(data, 3).enumerate() {
        if uint(field, 1)? != 1 {
            continue;
        }
        let address = text(field, 2)?;
        let port = uint(field, 3)?;
        let priority = uint(field, 4)?;
        if !address
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b'.' | b':'))
            || !(1..=65_535).contains(&port)
            || priority > u64::from(u32::MAX)
        {
            return Err(MALFORMED);
        }
        let kind: &[u8] = match uint(field, 5)? {
            1 => b"host",
            2 => b"prflx",
            3 => b"srflx",
            4 => b"relay",
            _ => return Err(MALFORMED),
        };
        any = true;
        write(b"a=candidate:");
        decimal((index + 1) as u64, write);
        write(b" 1 udp ");
        decimal(priority, write);
        write(b" ");
        write(address);
        write(b" ");
        decimal(port, write);
        write(b" typ ");
        write(kind);
        write(b"\r\n");
    }
    if !any {
        return Err(MALFORMED);
    }
    write(b"a=end-of-candidates\r\n");
    Ok(())
}
