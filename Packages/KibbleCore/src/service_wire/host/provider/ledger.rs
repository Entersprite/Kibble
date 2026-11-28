use crate::{
    operation::State,
    service_wire::{
        Operation, OperationFailure,
        host::provider::{
            LIMITS,
            commands::{
                birth, decode_operation, dispatch_exists, encode_operation, operation,
                store_operation,
            },
        },
    },
    storage::{Completion, Error, Reservation, Storage},
};
use serde_json::Value;

pub(in crate::service_wire::host) fn reserve(
    storage: &mut Storage<'_>,
    id: &str,
    intent: &[u8],
    now: f64,
) -> Result<Option<Operation>, Error> {
    let accepted = operation(id, "accepted", None, None);
    let mut existing = None;
    storage.reserve(
        Reservation {
            id: id.as_bytes(),
            intent,
            accepted: &encode_operation(&accepted)?,
            birth: birth(id),
        },
        LIMITS,
        || now,
        |value| {
            existing = Some(decode_operation(value)?);
            Ok(())
        },
    )?;
    Ok(existing)
}

pub(in crate::service_wire::host) fn recorded(
    existing: Option<Operation>,
) -> Result<Option<Value>, OperationFailure> {
    let Some(existing) = existing else {
        return Ok(None);
    };
    match State::from_wire(existing.state.as_bytes()) {
        State::Accepted => Ok(None),
        State::Succeeded => existing
            .result
            .map(Some)
            .ok_or_else(|| failure("invalidResponse")),
        State::Failed => Err(existing
            .failure
            .unwrap_or_else(|| failure("operationUnknown"))),
        _ => Err(failure("operationUnknown")),
    }
}

pub(in crate::service_wire::host) fn read(
    storage: &Storage<'_>,
    id: &str,
) -> Result<Operation, Error> {
    let mut result = None;
    storage.operation(id.as_bytes(), |value| {
        result = Some(decode_operation(value)?);
        Ok(())
    })?;
    result.ok_or(Error::Unknown)
}

pub(in crate::service_wire::host) fn claim(
    storage: &mut Storage<'_>,
    id: &str,
) -> Result<(), Error> {
    if read(storage, id)?.state != "accepted" {
        return Err(Error::Unknown);
    }
    if store_operation(storage, &operation(id, "dispatching", None, None))? != Completion::Stored {
        return Err(Error::Unknown);
    }
    Ok(())
}

pub(in crate::service_wire::host) fn succeed(
    storage: &mut Storage<'_>,
    id: &str,
    value: &Value,
) -> Result<(), Error> {
    if !dispatch_exists(storage, id)?
        || store_operation(
            storage,
            &operation(id, "succeeded", Some(value.clone()), None),
        )? != Completion::Stored
    {
        return Err(Error::Unknown);
    }
    Ok(())
}

pub(in crate::service_wire::host) fn mark_unknown(
    storage: &mut Storage<'_>,
    id: &str,
) -> Result<bool, Error> {
    if !dispatch_exists(storage, id)? {
        return Ok(false);
    }
    store_operation(storage, &operation(id, "unknown", None, None))?;
    Ok(true)
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}
