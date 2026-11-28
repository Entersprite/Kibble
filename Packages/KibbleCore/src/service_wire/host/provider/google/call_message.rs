use super::{micros, rich_message::INT32};
use crate::{pblite::Fields, storage::Error};
use serde_json::{Map, Value as Json, json};
use std::string::{String, ToString};

pub(super) fn apply(call: &Fields<'_, '_>, message: &mut Json) -> Result<(), Error> {
    let status = match call.integer_in(2, INT32).unwrap_or_default() {
        1 => "started".into(),
        2 => "missed".into(),
        3 => "ended".into(),
        status => status.to_string(),
    };
    message["callStatus"] = json!(status);
    let mut metadata = Map::new();
    if let Some(meet) = call.nested(1).and_then(|metadata| metadata.nested(1)) {
        let reference = meet.text(1).filter(|code| valid_reference(code));
        if let Some(reference) = reference {
            metadata.insert("reference".into(), json!(reference));
        }
        if let Some((url, _)) = join_url(meet.text(2), reference) {
            metadata.insert("joinURL".into(), json!(url));
        }
    }
    for (field, key) in [(3, "endedAt"), (4, "participantsChangedAt")] {
        if let Some(timestamp) = call.nested(field) {
            if let Some(value) = timestamp_date(&timestamp)? {
                metadata.insert(key.into(), json!(value));
            }
        }
    }
    if !metadata.is_empty() {
        message["callMetadata"] = Json::Object(metadata);
    }
    Ok(())
}

pub(super) fn valid_reference(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn join_url<'a>(
    url: Option<&'a str>,
    reference: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    let url = url?;
    let code = url.strip_prefix("https://meet.google.com/")?;
    (valid_reference(code) && reference.is_none_or(|value| value == code)).then_some((url, code))
}

pub(super) fn timestamp_date(timestamp: &Fields<'_, '_>) -> Result<Option<String>, Error> {
    let Some(seconds) = timestamp
        .integer(1)
        .filter(|n| (0..=253_402_300_799).contains(n))
    else {
        return Ok(None);
    };
    let nanos = timestamp.integer_in(2, INT32).unwrap_or_default();
    if !(0..1_000_000_000).contains(&nanos) {
        return Ok(None);
    }
    // Match the Swift Date round trip at sub-microsecond boundaries.
    const FOUNDATION_EPOCH: f64 = 978_307_200.0;
    let unix = seconds as f64 + nanos as f64 / 1e9;
    let unix = (unix - FOUNDATION_EPOCH) + FOUNDATION_EPOCH;
    let whole = unix.floor();
    let fraction = ((unix - whole) * 1e6).round() as i64;
    micros(whole as i64 * 1_000_000 + fraction)
        .map(Some)
        .ok_or(Error::Codec)
}
