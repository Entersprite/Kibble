use super::value::{normalize, object, parse, payload, string};
use super::{WireError, encode};
use serde_json::{Map, Value, value::RawValue};
use std::{string::String, vec::Vec};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationFailure {
    pub code: String,
    pub details: Option<Value>,
}

impl OperationFailure {
    pub(super) fn decode(raw: &RawValue) -> Result<Self, WireError> {
        let mut fields = object(raw)?;
        Ok(Self {
            code: string(fields.required("code")?)?,
            details: fields.optional("details").map(payload).transpose()?,
        })
    }

    pub(super) fn into_value(self) -> Result<Value, WireError> {
        let mut fields = Map::new();
        fields.insert("code".into(), self.code.into());
        if let Some(details) = self.details {
            fields.insert("details".into(), normalize(details)?);
        }
        Ok(fields.into())
    }
}

/// The SQLite ledger and the operation query share this representation.
/// Retain unknown state strings so an unfamiliar state cannot become retryable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Operation {
    pub id: String,
    pub state: String,
    pub result: Option<Value>,
    pub failure: Option<OperationFailure>,
}

impl Operation {
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut fields = object(parse(bytes)?)?;
        Ok(Self {
            id: string(fields.required("id")?)?,
            state: string(fields.required("state")?)?,
            result: fields.optional("result").map(payload).transpose()?,
            failure: fields
                .optional("failure")
                .map(OperationFailure::decode)
                .transpose()?,
        })
    }

    pub fn encode(self) -> Result<Vec<u8>, WireError> {
        encode(&self.into_value()?)
    }

    pub(super) fn into_value(self) -> Result<Value, WireError> {
        let mut fields = Map::new();
        fields.insert("id".into(), self.id.into());
        fields.insert("state".into(), self.state.into());
        if let Some(result) = self.result {
            fields.insert("result".into(), normalize(result)?);
        }
        if let Some(failure) = self.failure {
            fields.insert("failure".into(), failure.into_value()?);
        }
        Ok(Value::Object(fields))
    }
}

/// Recovery codec for hosts that use the Rust wire feature directly.
#[cfg(feature = "storage")]
#[derive(Default)]
pub struct OperationRecovery {
    id: String,
    unknown: Vec<u8>,
}

#[cfg(feature = "storage")]
impl crate::storage::RecoveryCodec for OperationRecovery {
    fn recover(
        &mut self,
        bytes: &[u8],
    ) -> Result<Option<crate::storage::Recovery<'_>>, crate::storage::Error> {
        use crate::{
            operation::State,
            storage::{Error, Recovery},
        };

        let mut operation = Operation::decode(bytes).map_err(|_| Error::Codec)?;
        if State::from_wire(operation.state.as_bytes()) != State::Dispatching {
            return Ok(None);
        }
        self.id.clone_from(&operation.id);
        operation.state = "unknown".into();
        operation.result = None;
        operation.failure = None;
        self.unknown = operation.encode().map_err(|_| Error::Codec)?;
        Ok(Some(Recovery {
            id: self.id.as_bytes(),
            unknown: &self.unknown,
        }))
    }
}
