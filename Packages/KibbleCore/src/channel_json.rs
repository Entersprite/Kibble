//! Borrowed JSON decoding for the fixed WebChannel header and array envelopes.
//! Payload slices retain their original bytes for the provider's value codec.

use crate::json::{Cursor, Kind, Number, ScanError};
use core::ops::Range;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// The host codec supplies diagnostics for malformed or exceptional input.
    RequiresCodec,
    NotAnArrayOfArrays,
    MalformedArray(usize),
    NonIntegerAid(usize),
    NoSessionIdentifier,
}

impl From<ScanError> for Error {
    fn from(_: ScanError) -> Self {
        Self::RequiresCodec
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Aid {
    Integer(i64),
    /// Decimal, exponent or out-of-range integer. Keep its original token for
    /// the existing JSON number conversions, including their binary rounding.
    Number(Range<usize>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArrayEntry {
    pub aid: Aid,
    pub payload: Range<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Session {
    /// Includes the JSON quotes and any original escapes.
    pub literal: Range<usize>,
    pub escaped: bool,
}

/// Entries passed to `read` are provisional until the complete envelope
/// succeeds, so a malformed tail cannot deliver a partial batch.
pub fn arrays(input: &[u8], read: impl FnMut(ArrayEntry)) -> Result<(), Error> {
    scan_arrays(Cursor::new(input), false, read)
}

#[cfg(feature = "provider-host")]
pub(super) fn host_arrays(input: &[u8], read: impl FnMut(ArrayEntry)) -> Result<(), Error> {
    scan_arrays(Cursor::for_channel_host(input), true, read)
}

fn scan_arrays(
    mut json: Cursor<'_>,
    host_numbers: bool,
    mut read: impl FnMut(ArrayEntry),
) -> Result<(), Error> {
    if !json.take(b'[') {
        let token = json.value(0)?;
        json.finish()?;
        return Err(if token.needs_codec && !host_numbers {
            Error::RequiresCodec
        } else {
            Error::NotAnArrayOfArrays
        });
    }

    let mut shape_error = None;
    let mut uncertain = false;
    let mut ignored_needs_codec = false;
    json.items(b']', |json, index| {
        if !json.take(b'[') {
            uncertain |= json.value(1)?.needs_codec;
            shape_error.get_or_insert(Error::MalformedArray(index));
            return Ok(());
        }
        let mut aid = None;
        let mut payload = None;
        json.items(b']', |json, field| {
            let token = json.value(2)?;
            uncertain |= token.needs_codec;
            match field {
                0 => aid = Some(token),
                1 => payload = Some(token.range),
                _ => ignored_needs_codec |= token.needs_codec,
            }
            Ok(())
        })?;
        match (aid, payload) {
            (Some(aid), Some(payload)) => match aid.kind {
                Kind::Number(Number::Integer(value)) => read(ArrayEntry {
                    aid: Aid::Integer(value),
                    payload,
                }),
                Kind::Number(Number::RequiresCodec) => read(ArrayEntry {
                    aid: Aid::Number(aid.range),
                    payload,
                }),
                _ => {
                    shape_error.get_or_insert(Error::NonIntegerAid(index));
                }
            },
            _ => {
                shape_error.get_or_insert(Error::MalformedArray(index));
            }
        }
        Ok(())
    })?;
    json.finish()?;
    if !host_numbers && (ignored_needs_codec || (shape_error.is_some() && uncertain)) {
        return Err(Error::RequiresCodec);
    }
    shape_error.map_or(Ok(()), Err)
}

pub fn session(input: &[u8]) -> Result<Session, Error> {
    scan_session(Cursor::new(input), false)
}

#[cfg(feature = "provider-host")]
pub(super) fn host_session(input: &[u8]) -> Result<Session, Error> {
    scan_session(Cursor::for_channel_host(input), true)
}

fn scan_session(mut json: Cursor<'_>, host_numbers: bool) -> Result<Session, Error> {
    let mut uncertain = false;
    let selected = string_at(&mut json, &[0, 1, 1], 0, &mut uncertain)?;
    json.finish()?;
    if uncertain && !host_numbers {
        return Err(Error::RequiresCodec);
    }
    selected.ok_or(Error::NoSessionIdentifier)
}

fn string_at(
    json: &mut Cursor<'_>,
    path: &[usize],
    depth: usize,
    uncertain: &mut bool,
) -> Result<Option<Session>, ScanError> {
    if let Some((&selected, remaining)) = path.split_first() {
        if json.take(b'[') {
            let mut result = None;
            json.items(b']', |json, index| {
                if index == selected {
                    result = string_at(json, remaining, depth + 1, uncertain)?;
                } else {
                    *uncertain |= json.value(depth + 1)?.needs_codec;
                }
                Ok(())
            })?;
            return Ok(result);
        }
    }
    let token = json.value(depth)?;
    *uncertain |= token.needs_codec;
    match token.kind {
        Kind::String { escaped } if path.is_empty() => Ok(Some(Session {
            literal: token.range,
            escaped,
        })),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrays_keep_large_signed_aids_and_original_payload_spans() {
        let bytes = b"[[9223372036854775807, {\"escaped\":\"\\u00e9\",\"n\":9007199254740993}],[-9223372036854775808,[true,null,]],]";
        let mut remaining = [
            (
                i64::MAX,
                &b"{\"escaped\":\"\\u00e9\",\"n\":9007199254740993}"[..],
            ),
            (i64::MIN, &b"[true,null,]"[..]),
        ]
        .into_iter();
        arrays(bytes, |entry| {
            let (aid, payload) = remaining.next().unwrap();
            assert_eq!(entry.aid, Aid::Integer(aid));
            assert_eq!(&bytes[entry.payload], payload);
        })
        .unwrap();
        assert!(remaining.next().is_none());
    }

    #[test]
    fn exceptional_numbers_are_borrowed_without_binary_rounding() {
        let bytes = b"[[1.0,[]],[-9223372036854775809,1e400]]";
        let mut numbers = [b"1.0".as_slice(), b"-9223372036854775809"].into_iter();
        arrays(bytes, |entry| {
            let Aid::Number(token) = entry.aid else {
                panic!("missing original number")
            };
            assert_eq!(Some(&bytes[token]), numbers.next());
        })
        .unwrap();
        assert!(numbers.next().is_none());
        assert_eq!(
            arrays(b"[[9223372036854775808,[]]]", |_| unreachable!()),
            Err(Error::NonIntegerAid(0))
        );
    }

    #[test]
    fn full_document_validation_precedes_shape_errors() {
        let mut provisional = 0;
        let result = arrays(b"[[1,[]],[2,[]]] true", |_| provisional += 1);
        assert_eq!(provisional, 2);
        assert_eq!(result, Err(Error::RequiresCodec));
        assert_eq!(
            arrays(b"[[false, []],{\"x\":1}]", |_| unreachable!()),
            Err(Error::NonIntegerAid(0))
        );
        assert_eq!(
            arrays(b"[[false, []],{\"x\":1e400}]", |_| unreachable!()),
            Err(Error::RequiresCodec)
        );
        assert_eq!(
            arrays(b"[[1, [], 1e400]]", |_| {}),
            Err(Error::RequiresCodec)
        );
        assert_eq!(
            arrays(b"[[1, \"\x80\"]]", |_| unreachable!()),
            Err(Error::RequiresCodec)
        );
        assert_eq!(
            arrays(br#"[[1,"\uD800"]]"#, |_| unreachable!()),
            Err(Error::RequiresCodec)
        );
    }

    #[test]
    fn session_reads_only_the_fixed_header_position_and_validates_the_tail() {
        let input = br#"[[99,["c","some\uD834\uDD1E\/sid"]],[0,"other"]]"#;
        let found = session(input).unwrap();
        assert!(found.escaped);
        assert_eq!(&input[found.literal], br#""some\uD834\uDD1E\/sid""#);
        let input = "[[0,[\"c\",\"é𝄞\"]]]".as_bytes();
        let found = session(input).unwrap();
        assert!(!found.escaped);
        assert_eq!(&input[found.literal], "\"é𝄞\"".as_bytes());
        assert_eq!(
            session(br#"[[0,["c",42]],[0,"unrelated"]]"#),
            Err(Error::NoSessionIdentifier)
        );
        assert_eq!(
            session(br#"[[0,["c","sid"]],[0,"\uD800"]]"#),
            Err(Error::RequiresCodec)
        );
    }
}
