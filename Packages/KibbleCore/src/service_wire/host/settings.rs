use super::super::{WireError, encode, encode_deadline, parse_deadline};
use super::records::identity;
use serde_json::{Map, Value, json};
use std::{borrow::ToOwned, collections::BTreeSet, string::String, vec::Vec};

pub(super) const SCHEMA_VERSION: i64 = 1;

pub(super) fn settings(input: &Value) -> Result<Value, WireError> {
    let fields = object(input)?;
    let version = optional(fields, "schemaVersion")
        .map(|version| version.as_i64().ok_or(WireError::WrongType))
        .transpose()?
        .unwrap_or(SCHEMA_VERSION);
    let records = optional(fields, "records")
        .map(|records| {
            records
                .as_array()
                .ok_or(WireError::WrongType)?
                .iter()
                .map(record)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    let mut value = json!({"schemaVersion": version, "records": records});
    if let Some(defaults) = optional(fields, "sharedDefaults") {
        value["sharedDefaults"] = rule(defaults)?;
    }
    Ok(value)
}

pub(super) fn has_unique_scopes(settings: &Value) -> Result<bool, WireError> {
    let records = settings["records"].as_array().ok_or(WireError::WrongType)?;
    let mut seen = BTreeSet::new();
    for record in records {
        let key = encode(&canonical_strings(&record["scope"]))?;
        if !seen.insert(key) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn rule(input: &Value) -> Result<Value, WireError> {
    let mut fields = object(input)?.clone();
    for key in ["delivery", "notifyAbout"] {
        if let Some(value) = fields.get(key) {
            if value.is_null() {
                fields.remove(key);
            } else {
                text(value)?;
            }
        }
    }
    for key in [
        "showsPreview",
        "showsUnread",
        "countsInBadge",
        "sharesTyping",
        "readReceipts",
    ] {
        if let Some(value) = fields.get(key) {
            if value.is_null() {
                fields.remove(key);
            } else if !value.is_boolean() {
                return Err(WireError::WrongType);
            }
        }
    }
    if let Some(value) = fields
        .remove("notificationSound")
        .filter(|value| !value.is_null())
    {
        let sound = object(&value)?;
        fields.insert(
            "notificationSound".into(),
            json!({
                "id": text(required(sound, "id")?)?,
                "name": text(required(sound, "name")?)?
            }),
        );
    }
    Ok(Value::Object(fields))
}

fn record(input: &Value) -> Result<Value, WireError> {
    let fields = object(input)?;
    Ok(json!({
        "scope": scope(required(fields, "scope")?)?,
        "value": value(required(fields, "value")?)?,
        "modifiedAt": date(required(fields, "modifiedAt")?)?,
        "modifiedBy": text(required(fields, "modifiedBy")?)?
    }))
}

fn scope(input: &Value) -> Result<Value, WireError> {
    let fields = object(input)?;
    let kind = text(required(fields, "type")?)?;
    Ok(match kind {
        "global" | "keywords" | "pause" => json!({"type": kind}),
        "section" => json!({"type": kind, "section": text(required(fields, "section")?)?}),
        "conversation" => {
            json!({"type": kind, "conversationID": text(required(fields, "conversationID")?)?})
        }
        _ => input.clone(),
    })
}

fn value(input: &Value) -> Result<Value, WireError> {
    let fields = object(input)?;
    let kind = text(required(fields, "type")?)?;
    Ok(match kind {
        "rule" => json!({"type": kind, "rule": rule(required(fields, "rule")?)?}),
        "keywords" => {
            let words = required(fields, "words")?
                .as_array()
                .ok_or(WireError::WrongType)?;
            let words = words.iter().map(text).collect::<Result<Vec<_>, _>>()?;
            json!({"type": kind, "words": words})
        }
        "pause" => json!({"type": kind, "pause": pause(required(fields, "pause")?)?}),
        _ => input.clone(),
    })
}

fn pause(input: &Value) -> Result<Value, WireError> {
    let fields = object(input)?;
    let kind = text(required(fields, "type")?)?;
    Ok(match kind {
        "off" | "untilResumed" => json!({"type": kind}),
        "until" => json!({"type": kind, "date": date(required(fields, "date")?)?}),
        _ => input.clone(),
    })
}

fn date(input: &Value) -> Result<Value, WireError> {
    Ok(encode_deadline(parse_deadline(text(input)?)?)?.into())
}

fn canonical_strings(value: &Value) -> Value {
    match value {
        Value::String(value) => identity(value).into(),
        Value::Array(values) => Value::Array(values.iter().map(canonical_strings).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (identity(key), canonical_strings(value)))
                .collect(),
        ),
        value => value.to_owned(),
    }
}

pub(super) fn object(value: &Value) -> Result<&Map<String, Value>, WireError> {
    value.as_object().ok_or(WireError::WrongType)
}

pub(super) fn required<'a>(
    fields: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Value, WireError> {
    let field = fields.get(key).ok_or(WireError::MissingField)?;
    if field.is_null() {
        Err(WireError::NullField)
    } else {
        Ok(field)
    }
}

fn optional<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    fields.get(key).filter(|value| !value.is_null())
}

pub(super) fn text(value: &Value) -> Result<&str, WireError> {
    value.as_str().ok_or(WireError::WrongType)
}
