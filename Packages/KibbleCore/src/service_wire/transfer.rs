use super::{Request, WireError, value::signed};
use crate::{
    service::Failure,
    transfer::{ChunkBounds, ChunkError, ChunkKind, MAXIMUM_CHUNK_BYTES},
};
use std::string::ToString;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BinaryChunkError {
    Refused(Failure),
    Payload(WireError),
    Bounds(ChunkError),
}

/// The validated payload of a binary request. The caller negotiates version
/// first, and supplies session authority independently when resolving the ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BinaryChunk<'a> {
    pub kind: ChunkKind,
    pub transfer_id: &'a str,
    pub bounds: ChunkBounds,
}

impl Request {
    pub fn binary_chunk(&self, body_bytes: usize) -> Result<BinaryChunk<'_>, BinaryChunkError> {
        if body_bytes > MAXIMUM_CHUNK_BYTES {
            return Err(BinaryChunkError::Bounds(ChunkError::FrameTooLarge));
        }
        let kind = match self.operation.as_str() {
            "readTransferChunk" => ChunkKind::Read,
            "writeTransferChunk" => ChunkKind::Write,
            _ => return Err(BinaryChunkError::Refused(Failure::UnsupportedOperation)),
        };
        if self.header.account_id.is_none() {
            return Err(BinaryChunkError::Refused(Failure::AccountRequired));
        }
        let payload = self.payload.as_object().ok_or_else(|| {
            BinaryChunkError::Payload(if self.payload.is_null() {
                WireError::NullField
            } else {
                WireError::WrongType
            })
        })?;
        let field = |name| {
            let value = payload
                .get(name)
                .ok_or(BinaryChunkError::Payload(WireError::MissingField))?;
            if value.is_null() {
                return Err(BinaryChunkError::Payload(WireError::NullField));
            }
            Ok(value)
        };
        let transfer_id = field("transferID")?
            .as_str()
            .ok_or(BinaryChunkError::Payload(WireError::WrongType))?;
        let raw_offset = field("offset")?
            .as_str()
            .ok_or(BinaryChunkError::Payload(WireError::WrongType))?;
        let offset = raw_offset
            .parse::<i64>()
            .ok()
            .filter(|offset| offset.to_string() == raw_offset)
            .ok_or(BinaryChunkError::Payload(WireError::InvalidValue))?;
        let count = signed(field("count")?).map_err(BinaryChunkError::Payload)?;
        let bounds = ChunkBounds::validate(kind, offset, count, body_bytes)
            .map_err(BinaryChunkError::Bounds)?;
        Ok(BinaryChunk {
            kind,
            transfer_id,
            bounds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::format;

    fn request(operation: &str, payload: &str) -> Request {
        Request::decode(format!(
            r#"{{"header":{{"requestID":"chunk","accountID":"cache","version":{{"major":1,"minor":0}}}},
              "operation":"{operation}","payload":{payload}}}"#,
        ).as_bytes()).unwrap()
    }

    #[test]
    fn parses_the_swift_shape_and_preserves_the_full_decimal_offset() {
        let want = i64::MAX - 2;
        let frame = request(
            "writeTransferChunk",
            &format!(r#"{{"transferID":"opaque","offset":"{want}","count":2.0,"count":3}}"#,),
        );
        let chunk = frame.binary_chunk(2).unwrap();
        assert_eq!(chunk.kind, ChunkKind::Write);
        assert_eq!(chunk.transfer_id, "opaque");
        assert_eq!(chunk.bounds.offset(), want as u64);
        let span = chunk
            .bounds
            .write_span(want as u64, i64::MAX as u64)
            .unwrap();
        assert_eq!(span.chunk.next_offset, i64::MAX as u64);
        assert!(span.chunk.is_complete);
    }

    #[test]
    fn distinguishes_malformed_metadata_and_out_of_range_bounds() {
        for (offset, expected) in [
            (
                json!("01"),
                BinaryChunkError::Payload(WireError::InvalidValue),
            ),
            (
                json!("-0"),
                BinaryChunkError::Payload(WireError::InvalidValue),
            ),
            (
                json!(9007199254740993u64),
                BinaryChunkError::Payload(WireError::WrongType),
            ),
            (
                json!("-1"),
                BinaryChunkError::Bounds(ChunkError::InvalidRequest),
            ),
        ] {
            let frame = request(
                "readTransferChunk",
                &json!({
                    "transferID":"opaque", "offset":offset, "count":1
                })
                .to_string(),
            );
            assert_eq!(frame.binary_chunk(0), Err(expected));
        }
        let mut frame = request(
            "readTransferChunk",
            r#"{"transferID":"opaque","offset":"0","count":1}"#,
        );
        assert_eq!(
            frame.binary_chunk(1),
            Err(BinaryChunkError::Bounds(ChunkError::InvalidRequest))
        );
        frame.header.account_id = None;
        assert_eq!(
            frame.binary_chunk(0),
            Err(BinaryChunkError::Refused(Failure::AccountRequired))
        );
        let huge = request(
            "readTransferChunk",
            r#"{"transferID":"opaque","offset":"0","count":9007199254740994}"#,
        );
        assert_eq!(
            huge.binary_chunk(0),
            Err(BinaryChunkError::Bounds(ChunkError::InvalidRequest))
        );
    }
}
