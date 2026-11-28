//! Wire framing for the Google WebChannel adapter.

use crate::utf8::utf8_scalar_width;

/// The first frame in a pending byte buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Frame {
    Incomplete,
    Complete { payload_start: usize, end: usize },
    MalformedLength { prefix_end: usize },
    LengthTooLarge { prefix_end: usize },
    InvalidPayload,
}

pub const MAXIMUM_CHUNK_LENGTH: usize = 32 * 1024 * 1024;

/// Finds one `<length>\n<payload>` frame. Length counts UTF-16 code units.
pub fn inspect_frame(input: &[u8]) -> Frame {
    // CRLF forms a single character in the original Swift reader. Only a
    // standalone LF ends the length prefix.
    let mut previous = None;
    let newline = input.iter().position(|&byte| {
        let found = byte == b'\n' && previous != Some(b'\r');
        previous = Some(byte);
        found
    });
    let Some(newline) = newline else {
        return Frame::Incomplete;
    };
    let Some((prefix, after_prefix)) = input.split_at_checked(newline) else {
        return Frame::Incomplete;
    };
    let Some((_, payload)) = after_prefix.split_first() else {
        return Frame::Incomplete;
    };
    if prefix.is_empty() || !prefix.iter().all(u8::is_ascii_digit) {
        return Frame::MalformedLength {
            prefix_end: newline,
        };
    }

    let mut remaining = 0;
    for &digit in prefix {
        remaining = remaining * 10 + usize::from(digit - b'0');
        if remaining > MAXIMUM_CHUNK_LENGTH {
            return Frame::LengthTooLarge {
                prefix_end: newline,
            };
        }
    }
    let payload_start = newline + 1;
    match payload_byte_count(payload, remaining) {
        Ok(Some(bytes)) => Frame::Complete {
            payload_start,
            end: payload_start + bytes,
        },
        Ok(None) => Frame::Incomplete,
        Err(()) => Frame::InvalidPayload,
    }
}

fn payload_byte_count(mut payload: &[u8], mut remaining: usize) -> Result<Option<usize>, ()> {
    let total = payload.len();
    while remaining > 0 {
        let Some(width) = utf8_scalar_width(payload)? else {
            return Ok(None);
        };
        // Four UTF-8 bytes encode a scalar above the BMP, which uses two
        // UTF-16 units. A frame may not split that pair.
        remaining = remaining
            .checked_sub(if width == 4 { 2 } else { 1 })
            .ok_or(())?;
        payload = payload.get(width..).ok_or(())?;
    }
    Ok(Some(total - payload.len()))
}

#[cfg(test)]
mod tests {
    use super::{Frame, inspect_frame};

    #[test]
    fn frames_a_payload_by_utf16_units() {
        let bytes = "3\né😀2\n[]".as_bytes();
        assert_eq!(inspect_frame(&bytes[..6]), Frame::Incomplete);
        assert_eq!(
            inspect_frame(bytes),
            Frame::Complete {
                payload_start: 2,
                end: 8
            }
        );
        assert_eq!(
            inspect_frame(&bytes[8..]),
            Frame::Complete {
                payload_start: 2,
                end: 4
            }
        );
        assert_eq!(
            inspect_frame(b"0\n"),
            Frame::Complete {
                payload_start: 2,
                end: 2
            }
        );
    }

    #[test]
    fn distinguishes_pending_and_invalid_length_prefixes() {
        assert_eq!(inspect_frame(b"1\r\n"), Frame::Incomplete);
        assert_eq!(
            inspect_frame(b"1\r\nx\n"),
            Frame::MalformedLength { prefix_end: 4 }
        );
        assert_eq!(inspect_frame(b"00033554432\n"), Frame::Incomplete);
        assert_eq!(
            inspect_frame(b"33554433\n"),
            Frame::LengthTooLarge { prefix_end: 8 }
        );
    }

    #[test]
    fn refuses_invalid_utf8_and_boundaries_inside_surrogate_pairs() {
        for bytes in [
            &b"1\n\x80"[..],
            b"1\n\xe0\x80\x80",     // Overlong UTF-8.
            b"1\n\xed\xa0\x80",     // Encoded surrogate.
            b"2\n\xf4\x90\x80\x80", // Above U+10FFFF.
            "1\n😀".as_bytes(),
        ] {
            assert_eq!(inspect_frame(bytes), Frame::InvalidPayload);
        }
    }
}
