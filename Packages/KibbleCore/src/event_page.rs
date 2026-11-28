//! Serialized service event delivery. Event and snapshot values are supplied
//! by the caller's domain codec; cursors and page bounds are owned here.

use crate::json_write::{text, unsigned};

pub use crate::service::MAXIMUM_FRAME_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidPayload,
    FrameTooLarge,
}

pub struct Cursor<'a> {
    pub account: &'a [u8],
    pub stream: &'a [u8],
    pub sequence: u64,
}

pub struct Event<'a> {
    pub cursor: Cursor<'a>,
    pub value: &'a [u8],
    pub live: bool,
}

pub struct Page<'a> {
    pub checkpoint: Cursor<'a>,
    pub snapshot: Option<&'a [u8]>,
    pub has_more: bool,
}

/// Identifiers are UTF-8. Each event value is a JSON object and a snapshot
/// value is a JSON array. Output is provisional until the function succeeds.
pub fn write<'a>(
    page: Page<'a>,
    events: impl IntoIterator<Item = Result<Event<'a>, Error>>,
    mut append: impl FnMut(&[u8]),
) -> Result<(), Error> {
    let mut remaining = Some(MAXIMUM_FRAME_BYTES);
    let mut emit = |chunk: &[u8]| {
        remaining = remaining.and_then(|size| size.checked_sub(chunk.len()));
        if remaining.is_some() {
            append(chunk);
        }
    };
    emit(br#"{"checkpoint":"#);
    write_cursor(page.checkpoint, &mut emit);
    emit(br#","events":["#);
    for (index, event) in events.into_iter().enumerate() {
        let event = event?;
        if index > 0 {
            emit(b",");
        }
        emit(br#"{"cursor":"#);
        write_cursor(event.cursor, &mut emit);
        emit(br#","event":"#);
        emit(event.value);
        emit(br#","isLiveArrival":"#);
        flag(event.live, &mut emit);
        emit(b"}");
    }
    emit(br#"],"hasMore":"#);
    flag(page.has_more, &mut emit);
    if let Some(snapshot) = page.snapshot {
        emit(br#","snapshot":"#);
        emit(snapshot);
    }
    emit(b"}");
    remaining.map(|_| ()).ok_or(Error::FrameTooLarge)
}

fn write_cursor(cursor: Cursor<'_>, append: &mut impl FnMut(&[u8])) {
    append(br#"{"accountID":"#);
    text(cursor.account, append);
    append(br#","sequence":""#);
    unsigned(cursor.sequence, append);
    append(br#"","streamID":"#);
    text(cursor.stream, append);
    append(b"}");
}

fn flag(value: bool, append: &mut impl FnMut(&[u8])) {
    append(if value { b"true" } else { b"false" });
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn cursor(sequence: u64) -> Cursor<'static> {
        Cursor {
            account: "é".as_bytes(),
            stream: b"live/\"",
            sequence,
        }
    }

    #[test]
    fn writes_exact_cursors_and_an_explicit_empty_snapshot() {
        let mut actual = Vec::new();
        let page = Page {
            checkpoint: cursor(u64::MAX),
            snapshot: Some(b"[]"),
            has_more: false,
        };
        let event = Event {
            cursor: cursor(u64::MAX - 1),
            value: br#"{"type":"future","value":{"n":18446744073709551615}}"#,
            live: true,
        };
        write(page, [Ok(event)], |chunk| actual.extend_from_slice(chunk)).unwrap();
        let expected = concat!(
            r#"{"checkpoint":{"accountID":"é","sequence":"18446744073709551615","streamID":"live/\""},"events":["#,
            r#"{"cursor":{"accountID":"é","sequence":"18446744073709551614","streamID":"live/\""},"#,
            r#""event":{"type":"future","value":{"n":18446744073709551615}},"isLiveArrival":true}],"hasMore":false,"snapshot":[]}"#,
        );
        assert_eq!(actual, expected.as_bytes());
    }

    #[test]
    fn accepts_an_exact_limit_and_discards_output_beyond_it() {
        fn make_page(snapshot: &[u8]) -> Page<'_> {
            Page {
                checkpoint: cursor(0),
                snapshot: Some(snapshot),
                has_more: false,
            }
        }
        let mut size = 0;
        write(make_page(b"[]"), [], |chunk| size += chunk.len()).unwrap();
        let mut snapshot = vec![b' '; MAXIMUM_FRAME_BYTES - size + 2];
        snapshot[0] = b'[';
        snapshot[MAXIMUM_FRAME_BYTES - size + 1] = b']';
        let mut emitted = 0;
        write(make_page(&snapshot), [], |chunk| emitted += chunk.len()).unwrap();
        assert_eq!(emitted, MAXIMUM_FRAME_BYTES);
        snapshot.push(b' ');
        assert_eq!(
            write(make_page(&snapshot), [], |_| {}),
            Err(Error::FrameTooLarge)
        );
    }
}
