//! The serialized reply shared by the embedded endpoint and the native host.

use crate::json_write::{text, unsigned};

pub(super) struct Address<'a> {
    pub request_id: &'a [u8],
    pub account_id: Option<&'a [u8]>,
    pub account_revision: Option<&'a [u8]>,
    pub major: u64,
    pub minor: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ResultKind {
    Success,
    Failure,
    Opaque,
}

/// Address strings are UTF-8. The caller supplies one encoded JSON result
/// value, or the full result object when its discriminator is opaque.
pub(super) fn write(
    address: Address<'_>,
    kind: ResultKind,
    value: &[u8],
    mut append: impl FnMut(&[u8]),
) {
    append(b"{");
    if let Some(account) = address.account_id {
        append(br#""accountID":"#);
        text(account, &mut append);
        append(b",");
    }
    if let Some(revision) = address.account_revision {
        append(br#""accountRevision":"#);
        text(revision, &mut append);
        append(b",");
    }
    append(br#""requestID":"#);
    text(address.request_id, &mut append);
    append(br#","result":"#);
    match kind {
        ResultKind::Success => append(br#"{"type":"success","value":"#),
        ResultKind::Failure => append(br#"{"type":"failure","value":"#),
        ResultKind::Opaque => {}
    }
    append(value);
    if kind != ResultKind::Opaque {
        append(b"}");
    }
    append(br#","version":{"major":"#);
    unsigned(address.major, &mut append);
    append(br#","minor":"#);
    unsigned(address.minor, &mut append);
    append(b"}}");
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    #[test]
    fn writes_exact_versions_escapes_and_optional_address() {
        let mut bytes = Vec::new();
        write(
            Address {
                request_id: "é/🙂\\\"\u{0}\u{1d}\r\n".as_bytes(),
                account_id: Some(b""),
                account_revision: None,
                major: u64::MAX,
                minor: 0,
            },
            ResultKind::Success,
            b"[null,1.23]",
            |part| bytes.extend_from_slice(part),
        );
        let expected = r#"{"accountID":"","requestID":"é/🙂\\\"\u0000\u001d\r\n","result":{"type":"success","value":[null,1.23]},"version":{"major":18446744073709551615,"minor":0}}"#;
        assert_eq!(bytes, expected.as_bytes());
    }
}
