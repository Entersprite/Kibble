//! Trusted provider lane for fixture use. This is separate from client frames.

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use kibble_core::{
    service_wire::host::{CommandOutcome, ControlHost, ProviderDelivery, ProviderIngressError},
    storage::Error,
};
use serde_json::Value;
use std::{
    io::{self, BufRead, Write},
    time::SystemTime,
};

pub fn run(
    host: &mut ControlHost,
    account: &str,
    clock: Option<DateTime<Utc>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = || clock.unwrap_or_else(|| SystemTime::now().into());
    let handle = host
        .open_provider(account, now())
        .map_err(|error| io::Error::other(format!("Could not start provider: {error:?}")))?;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let batch: Value = serde_json::from_str(&line)?;
        let id = batch
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let events = batch
            .get("events")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let events = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()?;
        let events: Vec<_> = events.iter().map(Vec::as_slice).collect();
        let previous = checkpoint(&batch, "previousCheckpoint")?;
        let next = checkpoint(&batch, "checkpoint")?;
        let delivery = ProviderDelivery {
            id,
            events: &events,
            previous_checkpoint: previous.as_deref(),
            checkpoint: next.as_deref(),
            is_live: batch["isLive"].as_bool().unwrap_or(false),
        };
        match host.commit_provider(&handle, &delivery, now()) {
            Ok(commit) => {
                output.write_all(b"event-page ")?;
                output.write_all(&commit.page)?;
                output.write_all(b"\n")?;
            }
            Err(error) => writeln!(output, "provider-error {}", code(error))?,
        }
    }
    host.close_provider(&handle);
    Ok(())
}

fn checkpoint(batch: &Value, key: &str) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
    match batch.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(STANDARD.decode(value.as_str().ok_or_else(invalid)?)?)),
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid provider fixture delivery",
    )
}

fn code(error: ProviderIngressError) -> &'static str {
    match error {
        ProviderIngressError::Storage(Error::ResynchronizationRequired) => {
            "resynchronizationRequired"
        }
        ProviderIngressError::Storage(Error::Conflict) => "operationConflict",
        ProviderIngressError::Storage(Error::FrameTooLarge) => "frameTooLarge",
        ProviderIngressError::Inactive => "accountDisabled",
        ProviderIngressError::AuthenticationLost => "authenticationRequired",
        ProviderIngressError::UnsupportedEvent => "unsupportedOperation",
        ProviderIngressError::Storage(_) => "other",
    }
}

pub fn fixture_outcome(command: Value) -> CommandOutcome {
    match command["text"].as_str() {
        Some("fixture-not-submitted") => CommandOutcome::NotSubmitted,
        Some("fixture-indeterminate") => CommandOutcome::Indeterminate,
        _ => CommandOutcome::Submitted,
    }
}
