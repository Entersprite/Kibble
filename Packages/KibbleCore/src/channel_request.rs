//! Google Chat WebChannel request fields, independent of URL, cookies and I/O.

const ACTIVE_PING: &[u8] = b"[null,[1,null,1,null,1,true]]";
const INACTIVE_PING: &[u8] = b"[null,[2,null,2,null,4,true]]";

#[derive(Clone, Copy)]
pub enum Request<'a> {
    Register,
    Handshake {
        rid: i64,
        cache_buster: &'a str,
    },
    Acknowledge(Poll<'a>),
    Reopen(Poll<'a>),
    Ping {
        forward: Forward<'a>,
        active: bool,
    },
    Subscribe {
        forward: Forward<'a>,
        event_json: &'a str,
    },
}

#[derive(Clone, Copy)]
pub struct Poll<'a> {
    pub sid: &'a str,
    pub aid: i64,
    pub cache_buster: &'a str,
}

#[derive(Clone, Copy)]
pub struct Forward<'a> {
    pub sid: &'a str,
    pub aid: i64,
    pub rid: i64,
    pub offset: i64,
}

#[derive(Clone, Copy)]
pub struct Metadata {
    pub path: &'static str,
    pub trace_label: &'static str,
    pub content_type: Option<&'static str>,
    pub post: bool,
}

impl Request<'_> {
    pub fn metadata(self) -> Metadata {
        let (trace_label, content_type, post) = match self {
            Self::Register => ("register", Some("application/x-protobuf"), false),
            Self::Handshake { .. } => ("handshake", None, false),
            Self::Acknowledge(_) => ("acknowledge", None, false),
            Self::Reopen(_) => ("reopen", None, false),
            Self::Ping { .. } => ("ping", Some("application/x-www-form-urlencoded"), true),
            Self::Subscribe { .. } => (
                "groupSubscription",
                Some("application/x-www-form-urlencoded"),
                true,
            ),
        };
        Metadata {
            path: if matches!(self, Self::Register) {
                "webchannel/register"
            } else {
                "webchannel/events"
            },
            trace_label,
            content_type,
            post,
        }
    }

    pub fn write_query(self, mut append: impl FnMut(&[u8])) {
        match self {
            Self::Register => append(b"ignore_compass_cookie=1"),
            Self::Handshake { rid, cache_buster } => {
                append(b"VER=8&RID=");
                decimal(rid, &mut append);
                append(b"&t=1&zx=");
                percent_encode(cache_buster.as_bytes(), &mut append);
                // The value is itself a form body. Preserve its inner percent escapes.
                append(b"&CVER=22&%24req=count%3D1%26ofs%3D0%26req0_data%3D%255B%255D&SID=null");
            }
            Self::Acknowledge(poll) => {
                poll_start(poll.sid, &mut append);
                append(b"&AID=");
                decimal(poll.aid, &mut append);
                append(b"&CI=0&TYPE=xmlhttp&zx=");
                percent_encode(poll.cache_buster.as_bytes(), &mut append);
                append(b"&t=1");
            }
            Self::Reopen(poll) => {
                poll_start(poll.sid, &mut append);
                append(b"&t=1&zx=");
                percent_encode(poll.cache_buster.as_bytes(), &mut append);
                append(b"&CI=0&TYPE=xmlhttp&AID=");
                decimal(poll.aid, &mut append);
            }
            Self::Ping { forward, .. } | Self::Subscribe { forward, .. } => {
                append(b"VER=8&RID=");
                decimal(forward.rid, &mut append);
                append(b"&t=1&SID=");
                percent_encode(forward.sid.as_bytes(), &mut append);
                append(b"&AID=");
                decimal(forward.aid, &mut append);
            }
        }
    }

    pub fn write_body(self, mut append: impl FnMut(&[u8])) {
        let (forward, event) = match self {
            Self::Ping { forward, active } => {
                (forward, if active { ACTIVE_PING } else { INACTIVE_PING })
            }
            Self::Subscribe {
                forward,
                event_json,
            } => (forward, event_json.as_bytes()),
            _ => return,
        };
        append(b"count=1&ofs=");
        decimal(forward.offset, &mut append);
        append(b"&req0_data=");
        percent_encode(event, &mut append);
    }
}

fn poll_start(sid: &str, append: &mut impl FnMut(&[u8])) {
    append(b"VER=8&RID=rpc&SID=");
    percent_encode(sid.as_bytes(), append);
}

pub(crate) fn decimal(value: i64, append: &mut impl FnMut(&[u8])) {
    if value < 0 {
        append(b"-");
    }
    let mut magnitude = value.unsigned_abs();
    let mut digits = [b'0'; 19];
    let mut offset = digits.len();
    for digit in digits.iter_mut().rev() {
        *digit = b'0' + (magnitude % 10) as u8;
        offset -= 1;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if let Some(digits) = digits.get(offset..) {
        append(digits);
    }
}

pub(crate) fn percent_encode(input: &[u8], append: &mut impl FnMut(&[u8])) {
    let mut start = 0;
    for (index, byte) in input.iter().copied().enumerate() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            continue;
        }
        if start != index {
            if let Some(run) = input.get(start..index) {
                append(run);
            }
        }
        append(&[b'%', hex(byte >> 4), hex(byte & 0xf)]);
        start = index + 1;
    }
    if let Some(run) = input.get(start..).filter(|run| !run.is_empty()) {
        append(run);
    }
}

fn hex(nibble: u8) -> u8 {
    match nibble {
        0..=9 => b'0' + nibble,
        _ => b'A' + (nibble - 10),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn query(request: Request<'_>) -> Vec<u8> {
        let mut result = Vec::new();
        request.write_query(|part| result.extend_from_slice(part));
        result
    }

    fn body(request: Request<'_>) -> Vec<u8> {
        let mut result = Vec::new();
        request.write_body(|part| result.extend_from_slice(part));
        result
    }

    #[test]
    fn handshake_and_reopen_preserve_wire_order_and_escape_utf8() {
        let handshake = Request::Handshake {
            rid: i64::MIN,
            cache_buster: "a+ é",
        };
        assert_eq!(
            query(handshake),
            b"VER=8&RID=-9223372036854775808&t=1&zx=a%2B%20%C3%A9&CVER=22&%24req=count%3D1%26ofs%3D0%26req0_data%3D%255B%255D&SID=null"
        );
        assert_eq!(handshake.metadata().path, "webchannel/events");
        assert!(!handshake.metadata().post);
        assert!(body(handshake).is_empty());
        let reopen = Request::Reopen(Poll {
            sid: "A_-.~%&雪",
            aid: i64::MAX,
            cache_buster: "",
        });
        assert_eq!(
            query(reopen),
            b"VER=8&RID=rpc&SID=A_-.~%25%26%E9%9B%AA&t=1&zx=&CI=0&TYPE=xmlhttp&AID=9223372036854775807"
        );
    }

    #[test]
    fn forward_request_keeps_offset_in_body_and_distinguishes_payloads() {
        let forward = Forward {
            sid: "",
            aid: 42,
            rid: 7,
            offset: 1,
        };
        let ping = Request::Ping {
            forward,
            active: false,
        };
        let subscription = Request::Subscribe {
            forward,
            event_json: "[null,\"☃/\"]",
        };
        assert_eq!(query(ping), b"VER=8&RID=7&t=1&SID=&AID=42");
        assert_eq!(query(subscription), query(ping));
        assert!(subscription.metadata().post);
        assert_eq!(
            body(ping),
            b"count=1&ofs=1&req0_data=%5Bnull%2C%5B2%2Cnull%2C2%2Cnull%2C4%2Ctrue%5D%5D"
        );
        assert_eq!(
            body(subscription),
            b"count=1&ofs=1&req0_data=%5Bnull%2C%22%E2%98%83%2F%22%5D"
        );
    }
}
