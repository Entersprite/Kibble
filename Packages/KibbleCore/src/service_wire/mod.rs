//! Request and reply envelopes for a host running the Rust service core.
//! Session authority comes from the transport, independently of these bytes.

mod events;
#[cfg(feature = "service-host")]
pub mod host;
mod operation;
#[cfg(feature = "storage")]
mod registry;
mod transfer;
mod value;
pub use events::{DeliveredEvent, EventCursor, EventPage};
#[cfg(feature = "storage")]
pub use operation::OperationRecovery;
pub use operation::{Operation, OperationFailure};
#[cfg(feature = "storage")]
pub use registry::RegistryLinkHistory;
pub use transfer::{BinaryChunk, BinaryChunkError};

use crate::reply_envelope::{self, Address, ResultKind};
use crate::request_envelope::{self, RequestEnvelope, Text};
use crate::service::{self, Failure};
use chrono::{DateTime, Utc, format::SecondsFormat};
use serde_json::{Map, Value, json, value::RawValue};
use std::{string::String, vec::Vec};
use value::{WireFields, normalize, object, parse, payload, string, unsigned};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    MissingField,
    NullField,
    WrongType,
    InvalidValue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
}

impl Version {
    pub const CURRENT: Self = Self { major: 1, minor: 0 };

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        Self::from_value(parse(bytes)?)
    }

    pub fn encode(self) -> Result<Vec<u8>, WireError> {
        encode(&self.into_value())
    }

    pub fn negotiate(self, peer: Self) -> Result<Self, Failure> {
        service::check_version(self.major, peer.major)?;
        Ok(Self {
            major: self.major,
            minor: self.minor.min(peer.minor),
        })
    }

    fn from_value(value: &RawValue) -> Result<Self, WireError> {
        let mut fields = object(value)?;
        Ok(Self {
            major: unsigned(fields.required("major")?)?,
            minor: unsigned(fields.required("minor")?)?,
        })
    }

    fn into_value(self) -> Value {
        json!({"major": self.major, "minor": self.minor})
    }
}

/// The request address is echoed in the reply, including the peer's version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Header {
    pub version: Version,
    pub request_id: String,
    pub account_id: Option<String>,
    pub account_revision: Option<String>,
}

impl Header {
    fn read(fields: &mut WireFields<'_>) -> Result<Self, WireError> {
        Ok(Self {
            version: Version::from_value(fields.required("version")?)?,
            request_id: string(fields.required("requestID")?)?,
            account_id: fields.optional("accountID").map(string).transpose()?,
            account_revision: fields.optional("accountRevision").map(string).transpose()?,
        })
    }

    fn into_fields(self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("version".into(), self.version.into_value());
        fields.insert("requestID".into(), self.request_id.into());
        if let Some(id) = self.account_id {
            fields.insert("accountID".into(), id.into());
        }
        if let Some(revision) = self.account_revision {
            fields.insert("accountRevision".into(), revision.into());
        }
        fields
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub header: Header,
    pub deadline: Option<DateTime<Utc>>,
    pub operation: String,
    pub payload: Value,
}

impl Request {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if let Some(fields) = request_envelope::inspect(bytes) {
            return Self::decode_fields(bytes, fields);
        }
        let mut fields = object(parse(bytes)?)?;
        let mut headers = object(fields.required("header")?)?;
        let header = Header::read(&mut headers)?;
        let deadline = headers
            .optional("deadline")
            .map(string)
            .transpose()?
            .as_deref()
            .map(parse_deadline)
            .transpose()?;
        let operation = string(fields.required("operation")?)?;
        let payload = payload(fields.required("payload")?)?;
        Ok(Self {
            header,
            deadline,
            operation,
            payload,
        })
    }

    fn decode_fields(bytes: &[u8], fields: RequestEnvelope) -> Result<Self, WireError> {
        let decode_text = |text: Text| string(parse(&bytes[text.literal])?);
        Ok(Self {
            header: Header {
                version: Version {
                    major: fields.major,
                    minor: fields.minor,
                },
                request_id: decode_text(fields.request_id)?,
                account_id: fields.account_id.map(decode_text).transpose()?,
                account_revision: fields.account_revision.map(decode_text).transpose()?,
            },
            deadline: fields
                .deadline
                .map(decode_text)
                .transpose()?
                .as_deref()
                .map(parse_deadline)
                .transpose()?,
            operation: decode_text(fields.operation)?,
            payload: payload(parse(&bytes[fields.payload])?)?,
        })
    }

    pub fn encode(self) -> Result<Vec<u8>, WireError> {
        let mut header = self.header.into_fields();
        if let Some(deadline) = self.deadline {
            header.insert("deadline".into(), encode_deadline(deadline)?.into());
        }
        encode(&json!({
            "header": header,
            "operation": self.operation,
            "payload": normalize(self.payload)?,
        }))
    }

    pub fn reply(&self, result: ReplyResult) -> Response {
        Response {
            header: self.header.clone(),
            result,
        }
    }

    /// A reservation is keyed by the owning account and the requested effect.
    /// The retry's request ID, version, revision and deadline are transport facts.
    pub fn canonical_intent(&self, account: String) -> Result<Vec<u8>, WireError> {
        Self {
            header: Header {
                version: Version::CURRENT,
                request_id: String::new(),
                account_id: Some(account),
                account_revision: None,
            },
            deadline: None,
            operation: self.operation.clone(),
            payload: self.payload.clone(),
        }
        .encode()
    }

    pub fn admit_control(
        &self,
        current: Version,
        ready: bool,
        now: DateTime<Utc>,
        access: service::AccountAccess,
    ) -> Result<service::ControlRoute, Failure> {
        current.negotiate(self.header.version)?;
        service::check_availability(ready, self.deadline.is_some_and(|deadline| deadline <= now))?;
        service::route_control(self.operation.as_bytes(), access)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplyResult {
    Success(Value),
    Failure {
        code: String,
        details: Option<Value>,
    },
    Unknown {
        type_name: String,
        fields: Map<String, Value>,
    },
}

impl ReplyResult {
    fn from_value(value: &RawValue) -> Result<Self, WireError> {
        let mut result = object(value)?;
        let kind = string(result.required("type")?)?;
        match kind.as_str() {
            "success" => Ok(Self::Success(payload(result.required("value")?)?)),
            "failure" => {
                let OperationFailure { code, details } =
                    OperationFailure::decode(result.required("value")?)?;
                Ok(Self::Failure { code, details })
            }
            _ => Ok(Self::Unknown {
                type_name: kind,
                fields: result.into_payload()?,
            }),
        }
    }

    fn encode(self) -> Result<(ResultKind, Vec<u8>), WireError> {
        match self {
            Self::Success(value) => Ok((ResultKind::Success, encode(&normalize(value)?)?)),
            Self::Failure { code, details } => {
                let failure = OperationFailure { code, details }.into_value()?;
                Ok((ResultKind::Failure, encode(&failure)?))
            }
            Self::Unknown {
                type_name,
                mut fields,
            } => {
                if matches!(type_name.as_str(), "success" | "failure") {
                    return Err(WireError::InvalidValue);
                }
                fields.insert("type".into(), type_name.into());
                Ok((
                    ResultKind::Opaque,
                    encode(&normalize(Value::Object(fields))?)?,
                ))
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub header: Header,
    pub result: ReplyResult,
}

impl Response {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut fields = object(parse(bytes)?)?;
        Ok(Self {
            header: Header::read(&mut fields)?,
            result: ReplyResult::from_value(fields.required("result")?)?,
        })
    }

    pub fn encode(self) -> Result<Vec<u8>, WireError> {
        let (kind, value) = self.result.encode()?;
        let header = self.header;
        let address = Address {
            request_id: header.request_id.as_bytes(),
            account_id: header.account_id.as_deref().map(str::as_bytes),
            account_revision: header.account_revision.as_deref().map(str::as_bytes),
            major: header.version.major,
            minor: header.version.minor,
        };
        let mut reply = Vec::with_capacity(value.len());
        reply_envelope::write(address, kind, &value, |part| reply.extend_from_slice(part));
        Ok(reply)
    }
}

fn parse_deadline(raw: &str) -> Result<DateTime<Utc>, WireError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|date| date.to_utc())
        .map_err(|_| WireError::InvalidValue)
}

fn encode_deadline(deadline: DateTime<Utc>) -> Result<String, WireError> {
    let micros = (deadline.timestamp_subsec_nanos() + 500) / 1000;
    let seconds = deadline.timestamp() + i64::from(micros / 1_000_000);
    // The service contract uses four-digit years. The bounds account for
    // rounding carrying past midnight at the upper end.
    if !(-62_167_219_200..253_402_300_800).contains(&seconds) {
        return Err(WireError::InvalidValue);
    }
    let rounded = DateTime::from_timestamp(seconds, micros % 1_000_000 * 1000)
        .ok_or(WireError::InvalidValue)?;
    let precision = if micros % 1000 == 0 {
        SecondsFormat::Millis
    } else {
        SecondsFormat::Micros
    };
    Ok(rounded.to_rfc3339_opts(precision, true))
}

fn encode(value: &Value) -> Result<Vec<u8>, WireError> {
    serde_json::to_vec(value).map_err(|_| WireError::InvalidValue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_version_numbers_do_not_use_payload_precision() {
        for (bytes, expected) in [
            (&br#"{"major":1.0,"minor":1e2}"#[..], 100),
            (br#"{"major":1,"minor":18446744073709551615.0}"#, u64::MAX),
            (br#"{"major":1,"minor":-0.0}"#, 0),
            (
                br#"{"major":1,"minor":900719925474099300e-2}"#,
                9_007_199_254_740_993,
            ),
        ] {
            assert_eq!(
                Version::decode(bytes),
                Ok(Version {
                    major: 1,
                    minor: expected
                })
            );
        }
        for bytes in [
            &br#"{"major":1,"minor":1e-3}"#[..],
            br#"{"major":1,"minor":9007199254740993.001}"#,
            br#"{"major":1,"minor":18446744073709551616.0}"#,
        ] {
            assert_eq!(Version::decode(bytes), Err(WireError::InvalidValue));
        }
    }

    #[test]
    fn unknown_reply_keeps_extension_fields_and_cannot_encode_as_success() {
        let input = br#"{"requestID":"r","result":{"future":[false,0],"type":"pending","value":{"a":1}},"version":{"major":2,"minor":0}}"#;
        let response = Response::decode(input).unwrap();
        assert!(
            matches!(&response.result, ReplyResult::Unknown { type_name, .. } if type_name == "pending")
        );
        assert_eq!(response.encode().unwrap(), input);
        assert_eq!(
            ReplyResult::Unknown {
                type_name: "success".into(),
                fields: Map::new()
            }
            .encode(),
            Err(WireError::InvalidValue)
        );
    }

    #[test]
    fn a_request_cannot_supply_the_account_access_used_for_admission() {
        let input = br#"{"header":{"requestID":"r","accountID":"foreign","version":{"major":1,"minor":2}},"operation":"loadConversations","payload":{"authorized":true},"hasAllAccountAccess":true}"#;
        let request = Request::decode(input).unwrap();
        assert_eq!(
            request.admit_control(
                Version::CURRENT,
                true,
                DateTime::UNIX_EPOCH,
                service::AccountAccess::Unauthorized
            ),
            Err(Failure::NotAuthorized)
        );
        assert_eq!(
            request
                .reply(ReplyResult::Success(Value::Null))
                .header
                .version,
            Version { major: 1, minor: 2 }
        );
    }
}
