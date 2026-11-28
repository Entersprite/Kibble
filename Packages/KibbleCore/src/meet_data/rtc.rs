//! Conversion between native audio SDP and Meet's structured media configuration.

#[path = "rtc_answer.rs"]
mod answer;
#[path = "rtc_offer.rs"]
mod offer;
#[path = "rtc_video.rs"]
mod video;
#[path = "rtc_video_answer.rs"]
mod video_answer;

pub use super::video_source::VideoSource;
pub use answer::{AnswerError, write_answer};
pub use offer::{AudioOffer, parse_offer};
pub use video::{VideoOffer, parse_video_offer};
pub use video_answer::{VideoAnswerError, write_video_answer};

use super::Error;

const MALFORMED: Error = Error::Malformed;

fn valid_sdp(sdp: &[u8]) -> bool {
    sdp.len() < 100_000 && !sdp.iter().any(|&byte| byte == 0) && super::utf8(sdp).is_some()
}

fn atom(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= 512 && bytes.iter().all(|byte| (33..=126).contains(byte))
}

fn credential(bytes: &[u8], minimum: usize) -> bool {
    (minimum..=256).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

pub fn remote_credential(bytes: &[u8], minimum: usize) -> bool {
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if !(minimum..=256).contains(&bytes.len())
        || padding > 2
        || (padding != 0 && bytes.len() % 4 != 0)
    {
        return false;
    }
    let Some(body) = bytes.get(..bytes.len() - padding) else {
        return false;
    };
    credential(body, 1)
        || body
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn fingerprint(bytes: &[u8]) -> bool {
    let mut count = 0;
    for part in bytes.split(|&byte| byte == b':') {
        if part.len() != 2
            || !(part.iter().all(u8::is_ascii_hexdigit)
                || part.starts_with(b"+") && part.last().is_some_and(u8::is_ascii_hexdigit)
                || part == b"-0")
        {
            return false;
        }
        count += 1;
    }
    count == 32
}

fn tokens(bytes: &[u8], separator: u8) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(move |&byte| byte == separator)
        .filter(|part| !part.is_empty())
}

fn unsigned(bytes: &[u8]) -> Option<u64> {
    let digits = bytes.strip_prefix(b"+").unwrap_or(bytes);
    if let Some(negative) = digits.strip_prefix(b"-") {
        return (!bytes.starts_with(b"+")
            && !negative.is_empty()
            && negative.iter().all(|&byte| byte == b'0'))
        .then_some(0);
    }
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u64, |value, byte| {
        let digit = byte.checked_sub(b'0').filter(|&digit| digit < 10)?;
        value.checked_mul(10)?.checked_add(u64::from(digit))
    })
}

fn decimal(mut value: u64, write: &mut impl FnMut(&[u8])) {
    let mut digits = [0; 20];
    for (index, digit) in digits.iter_mut().rev().enumerate() {
        *digit = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            if let Some(tail) = digits.get(digits.len() - 1 - index..) {
                write(tail);
            }
            return;
        }
    }
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = bytes;
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        for (index, &byte) in rest.iter().enumerate() {
            let tail = rest.get(index..)?;
            let width = match byte {
                b'\n' | b'\r' | 0x0b | 0x0c => 1,
                0xc2 if tail.starts_with(&[0xc2, 0x85]) => 2,
                0xe2 if tail.starts_with(&[0xe2, 0x80, 0xa8])
                    || tail.starts_with(&[0xe2, 0x80, 0xa9]) =>
                {
                    3
                }
                _ => continue,
            };
            let head = rest.get(..index)?;
            rest = rest.get(index + width..)?;
            return Some(head);
        }
        Some(core::mem::take(&mut rest))
    })
    .filter(|line| !line.is_empty())
}

fn trim_spaces(bytes: &[u8]) -> &[u8] {
    // Foundation's horizontal whitespace set includes U+200B. Match it at
    // UTF-8 scalar boundaries without normalizing any codec parameter.
    let Some(text) = super::utf8(bytes) else {
        return bytes;
    };
    text.trim_matches(|ch: char| {
        matches!(
            ch as u32,
            0x09 | 0x20 | 0xa0 | 0x1680 | 0x2000..=0x200b | 0x202f | 0x205f | 0x3000
        )
    })
    .as_bytes()
}
