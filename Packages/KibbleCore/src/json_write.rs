//! Scalar formatting for the serialized service envelopes.

pub(super) fn text(value: &[u8], append: &mut impl FnMut(&[u8])) {
    append(b"\"");
    let mut start = 0;
    for (offset, &byte) in value.iter().enumerate() {
        let escape: &[u8] = match byte {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            8 => b"\\b",
            9 => b"\\t",
            10 => b"\\n",
            12 => b"\\f",
            13 => b"\\r",
            0..=31 => &[b'\\', b'u', b'0', b'0', hex(byte >> 4), hex(byte & 15)],
            _ => continue,
        };
        if let Some(prefix) = value.get(start..offset) {
            append(prefix);
        }
        append(escape);
        start = offset + 1;
    }
    append(value.get(start..).unwrap_or_default());
    append(b"\"");
}

fn hex(nibble: u8) -> u8 {
    match nibble {
        0..=9 => b'0' + nibble,
        _ => b'a' + (nibble - 10),
    }
}

pub(super) fn unsigned(mut value: u64, append: &mut impl FnMut(&[u8])) {
    let mut digits = [0; 20];
    let mut start = digits.len();
    for digit in digits.iter_mut().rev() {
        start -= 1;
        *digit = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    append(digits.get(start..).unwrap_or_default());
}
