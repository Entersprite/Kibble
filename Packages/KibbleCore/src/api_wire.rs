//! Request queries and response framing for the Google Chat protobuf API.

use crate::channel_request::{decimal, percent_encode};

pub fn write_query(counter: i64, api_key: &[u8], mut append: impl FnMut(&[u8])) {
    append(b"c=");
    decimal(counter, &mut append);
    append(b"&rt=b&alt=proto&key=");
    percent_encode(api_key, &mut append);
}

pub fn looks_base64(input: &[u8]) -> bool {
    let mut count = 0usize;
    for &byte in input {
        if base64_whitespace(byte) {
            continue;
        }
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')) {
            return false;
        }
        count += 1;
    }
    count != 0 && count % 4 == 0
}

pub(crate) fn base64_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}
