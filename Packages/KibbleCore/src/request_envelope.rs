//! Borrowed fields of a serialized service request. The trusted session and
//! operation-specific decoding belong to the service endpoint.

use crate::json::{Cursor, Kind, Number, ScanError, Token};
use core::ops::Range;

#[derive(Debug, Eq, PartialEq)]
pub struct Text {
    /// The original JSON string including quotes.
    pub literal: Range<usize>,
    pub escaped: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RequestEnvelope {
    pub major: u64,
    pub minor: u64,
    pub request_id: Text,
    pub account_id: Option<Text>,
    pub account_revision: Option<Text>,
    pub deadline: Option<Text>,
    pub operation: Text,
    pub payload: Range<usize>,
}

/// Reads the first occurrence of each known field and validates the complete
/// document. Exceptional key and number spellings defer to the value codec.
pub fn inspect(input: &[u8]) -> Option<RequestEnvelope> {
    read(&mut Cursor::new(input)).ok()
}

fn read(json: &mut Cursor<'_>) -> Result<RequestEnvelope, ScanError> {
    let mut header = None;
    let mut operation = None;
    let mut payload = None;
    json.require(b'{')?;
    json.items(b'}', |json, _| {
        let key = json.key()?;
        json.require(b':')?;
        match key {
            b"header" if header.is_none() => header = Some(read_header(json)?),
            b"operation" if operation.is_none() => operation = Some(text(json.value(1)?)?),
            b"payload" if payload.is_none() => payload = Some(json.value(1)?.range),
            _ => {
                json.value(1)?;
            }
        }
        Ok(())
    })?;
    json.finish()?;

    let header = header.ok_or(ScanError)?;
    Ok(RequestEnvelope {
        major: header.major,
        minor: header.minor,
        request_id: header.request_id,
        account_id: header.account_id,
        account_revision: header.account_revision,
        deadline: header.deadline,
        operation: operation.ok_or(ScanError)?,
        payload: payload.ok_or(ScanError)?,
    })
}

struct Header {
    major: u64,
    minor: u64,
    request_id: Text,
    account_id: Option<Text>,
    account_revision: Option<Text>,
    deadline: Option<Text>,
}

fn read_header(json: &mut Cursor<'_>) -> Result<Header, ScanError> {
    let mut version = None;
    let mut request_id = None;
    let mut account_id = None;
    let mut account_revision = None;
    let mut deadline = None;
    json.require(b'{')?;
    json.items(b'}', |json, _| {
        let key = json.key()?;
        json.require(b':')?;
        if key == b"version" && version.is_none() {
            version = Some(read_version(json)?);
            return Ok(());
        }
        let token = json.value(2)?;
        match key {
            b"requestID" => request_id.get_or_insert(token),
            b"accountID" => account_id.get_or_insert(token),
            b"accountRevision" => account_revision.get_or_insert(token),
            b"deadline" => deadline.get_or_insert(token),
            _ => return Ok(()),
        };
        Ok(())
    })?;
    let (major, minor) = version.ok_or(ScanError)?;
    Ok(Header {
        major,
        minor,
        request_id: text(request_id.ok_or(ScanError)?)?,
        account_id: optional_text(account_id)?,
        account_revision: optional_text(account_revision)?,
        deadline: optional_text(deadline)?,
    })
}

fn read_version(json: &mut Cursor<'_>) -> Result<(u64, u64), ScanError> {
    let mut major = None;
    let mut minor = None;
    json.require(b'{')?;
    json.items(b'}', |json, _| {
        let key = json.key()?;
        json.require(b':')?;
        let token = json.value(3)?;
        match key {
            b"major" if major.is_none() => major = Some(unsigned(token.kind)?),
            b"minor" if minor.is_none() => minor = Some(unsigned(token.kind)?),
            _ => {}
        }
        Ok(())
    })?;
    Ok((major.ok_or(ScanError)?, minor.ok_or(ScanError)?))
}

fn text(token: Token) -> Result<Text, ScanError> {
    let Kind::String { escaped } = token.kind else {
        return Err(ScanError);
    };
    Ok(Text {
        literal: token.range,
        escaped,
    })
}

fn optional_text(token: Option<Token>) -> Result<Option<Text>, ScanError> {
    token
        .filter(|token| !matches!(token.kind, Kind::Null))
        .map(text)
        .transpose()
}

fn unsigned(kind: Kind) -> Result<u64, ScanError> {
    match kind {
        Kind::Number(Number::Integer(value)) => u64::try_from(value).map_err(|_| ScanError),
        Kind::Number(Number::Unsigned(value)) => Ok(value),
        _ => Err(ScanError),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_first_occurrence_and_borrows_exact_fields() {
        let bytes = br#"{
            "operation": "listAccounts", "operation": true,
            "header": {
                "version": {"minor": 18446744073709551615, "major": 1, "major": 3},
                "requestID": "r\u00e9", "accountID": null, "accountID": "ignored",
                "accountRevision": "version", "deadline": null
            },
            "header": null, "payload": [1.5e2, null], "payload": {}
        }"#;
        let envelope = inspect(bytes).unwrap();
        assert_eq!((envelope.major, envelope.minor), (1, u64::MAX));
        assert!(envelope.request_id.escaped);
        assert_eq!(&bytes[envelope.request_id.literal], br#""r\u00e9""#);
        assert_eq!(envelope.account_id, None);
        assert_eq!(
            &bytes[envelope.account_revision.unwrap().literal],
            b"\"version\""
        );
        assert_eq!(envelope.deadline, None);
        assert_eq!(&bytes[envelope.payload], b"[1.5e2, null]");
        assert_eq!(&bytes[envelope.operation.literal], b"\"listAccounts\"");
    }

    #[test]
    fn defers_invalid_and_exceptional_input_to_the_codec() {
        for bytes in [
            br#"{"header":{"version":{"major":1.0,"minor":0},"requestID":"x"},"operation":"x","payload":null}"#.as_slice(),
            br#"{"header":{"version":{"major":1,"minor":0},"requestID":"x"},"oper\u0061tion":"x","payload":null}"#,
            br#"{"header":{"version":{"major":1,"minor":0},"requestID":"x"},"operation":"x","payload":null} true"#,
            br#"{"header":{"version":{"major":1,"minor":0},"requestID":"x"},"operation":"x","payload":1e}"#,
            br#"{"header":{"version":{"major":1,"minor":0},"requestID":"x"},"operation":"x"}"#,
        ] {
            assert_eq!(inspect(bytes), None);
        }
    }
}
