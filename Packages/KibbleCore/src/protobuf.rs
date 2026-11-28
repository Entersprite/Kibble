//! Byte offsets and scalar values for a schema-independent protobuf walk.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Field {
    pub number: u64,
    pub wire_type: u8,
    pub payload_start: usize,
    pub end: usize,
    pub varint: u64,
}

pub fn read_field(input: &[u8]) -> Option<Field> {
    let (tag, tag_width) = read_varint(input)?;
    let number = tag >> 3;
    if number == 0 {
        return None;
    }

    let remainder = input.get(tag_width..)?;
    let wire_type = (tag & 7) as u8;
    let (length_width, value_width, varint) = match wire_type {
        0 => {
            let (value, width) = read_varint(remainder)?;
            (0, width, value)
        }
        1 => (0, 8, 0),
        2 => {
            let (length, width) = read_varint(remainder)?;
            (width, usize::try_from(length).ok()?, 0)
        }
        5 => (0, 4, 0),
        _ => return None,
    };
    if value_width > remainder.len() - length_width {
        return None;
    }

    let payload_start = tag_width + length_width;
    Some(Field {
        number,
        wire_type,
        payload_start,
        end: payload_start + value_width,
        varint,
    })
}

pub fn read_varint(input: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0;
    for (index, &byte) in input.iter().take(10).enumerate() {
        // The Swift reader retained the low 64 bits even when a terminating
        // tenth byte had other bits set.
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Field, read_field, read_varint};

    #[test]
    fn reads_offsets_and_values_without_a_schema() {
        assert_eq!(
            read_field(&[0xa2, 0x06, 0x02, 0x68, 0x69, 0x00]),
            Some(Field {
                number: 100,
                wire_type: 2,
                payload_start: 3,
                end: 5,
                varint: 0
            })
        );
        assert_eq!(
            read_field(&[0x20, 0x80, 0x01]),
            Some(Field {
                number: 4,
                wire_type: 0,
                payload_start: 1,
                end: 3,
                varint: 128
            })
        );
    }

    #[test]
    fn rejects_an_unreadable_top_level_field() {
        for input in [
            &b"\x22\x02\x68"[..], // Truncated length-delimited field.
            b"\x13\x08\x05",      // Unsupported group wire type.
            b"\x08\x80",          // Unterminated varint value.
            b"\x00\x00",          // Field number zero.
        ] {
            assert_eq!(read_field(input), None);
        }
    }

    #[test]
    fn retains_the_low_64_bits_of_a_terminated_tenth_byte() {
        assert_eq!(read_varint(&[0x80; 10]), None);
        let mut bytes = [0xff; 10];
        bytes[9] = 0x7f;
        assert_eq!(read_varint(&bytes), Some((u64::MAX, 10)));
    }
}
