use super::WireError;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value, value::RawValue};
use std::{collections::BTreeMap, fmt, string::String, vec::Vec};

pub(super) struct WireFields<'a>(BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for WireFields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = WireFields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((name, value)) = map.next_entry()? {
                    fields.entry(name).or_insert(value);
                }
                Ok(WireFields(fields))
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<&RawValue, WireError> {
    serde_json::from_slice(bytes).map_err(|_| WireError::InvalidValue)
}

pub(super) fn object(raw: &RawValue) -> Result<WireFields<'_>, WireError> {
    match raw.get().as_bytes().first() {
        Some(b'{') => serde_json::from_str(raw.get()).map_err(|_| WireError::InvalidValue),
        Some(b'n') => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}

impl<'a> WireFields<'a> {
    pub(super) fn required(&mut self, key: &str) -> Result<&'a RawValue, WireError> {
        self.0.remove(key).ok_or(WireError::MissingField)
    }

    pub(super) fn optional(&mut self, key: &str) -> Option<&'a RawValue> {
        self.0.remove(key).filter(|value| value.get() != "null")
    }

    pub(super) fn into_payload(self) -> Result<Map<String, Value>, WireError> {
        self.0
            .into_iter()
            .map(|(key, raw)| Ok((key, payload(raw)?)))
            .collect()
    }
}

pub(super) fn string(raw: &RawValue) -> Result<String, WireError> {
    match raw.get().as_bytes().first() {
        Some(b'"') => serde_json::from_str(raw.get()).map_err(|_| WireError::InvalidValue),
        Some(b'n') => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}

pub(super) fn unsigned(raw: &RawValue) -> Result<u64, WireError> {
    let number = raw.get();
    match number.as_bytes().first() {
        Some(b'-' | b'0'..=b'9') => number
            .parse()
            .ok()
            .or_else(|| exact_unsigned(number))
            .ok_or(WireError::InvalidValue),
        Some(b'n') => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}

/// Decode an integer after the dynamic payload's binary64 conversion.
pub(super) fn signed(value: &Value) -> Result<i64, WireError> {
    let number = value.as_number().ok_or(WireError::WrongType)?;
    number
        .as_i64()
        .or_else(|| {
            let value = number.as_f64()?;
            let minimum = i64::MIN as f64;
            (value.trunc() == value && (minimum..-minimum).contains(&value)).then_some(value as i64)
        })
        .ok_or(WireError::InvalidValue)
}

pub(super) fn payload(raw: &RawValue) -> Result<Value, WireError> {
    serde_json::from_str::<Payload>(raw.get())
        .map_err(|_| WireError::InvalidValue)
        .and_then(|value| normalize(value.0))
}

// Match Foundation's first-key precedence at every object depth. No JSON
// object key is interpreted as an internal marker for another JSON type.
struct Payload(Value);

impl<'de> Deserialize<'de> for Payload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PayloadVisitor;

        impl<'de> Visitor<'de> for PayloadVisitor {
            type Value = Payload;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON payload")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Payload, E> {
                Ok(Payload(value.into()))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Payload, E> {
                Ok(Payload(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Payload, E> {
                Ok(Payload(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Payload, E> {
                Ok(Payload(value.into()))
            }

            fn visit_str<E>(self, value: &str) -> Result<Payload, E> {
                Ok(Payload(value.into()))
            }

            fn visit_unit<E>(self) -> Result<Payload, E> {
                Ok(Payload(Value::Null))
            }

            fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<Payload, S::Error> {
                let mut values = Vec::new();
                while let Some(Payload(value)) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(Payload(values.into()))
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Payload, M::Error> {
                let mut fields = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if let serde_json::map::Entry::Vacant(entry) = fields.entry(key) {
                        let Payload(value) = map.next_value()?;
                        entry.insert(value);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(Payload(fields.into()))
            }
        }

        deserializer.deserialize_any(PayloadVisitor)
    }
}

// Foundation accepts integral decimal and exponent notation for UInt fields.
// Check the decimal digits before conversion to avoid rounding a fractional
// or out-of-range version into a valid integer.
fn exact_unsigned(number: &str) -> Option<u64> {
    let unsigned = number.strip_prefix('-').unwrap_or(number);
    let magnitude = crate::decimal::exact_magnitude(unsigned)?;
    (magnitude == 0 || unsigned.len() == number.len()).then_some(magnitude)
}

/// Dynamic payload numbers have the service's binary64 precision. Typed
/// counters and identities use their own field encoding.
pub(super) fn normalize(mut value: Value) -> Result<Value, WireError> {
    normalize_value(&mut value)?;
    Ok(value)
}

fn normalize_value(value: &mut Value) -> Result<(), WireError> {
    match value {
        Value::Number(number) => {
            let float = number.as_f64().ok_or(WireError::InvalidValue)?;
            *number = if float.trunc() == float && float.abs() <= 9_007_199_254_740_992.0 {
                Number::from(float as i64)
            } else {
                Number::from_f64(float).ok_or(WireError::InvalidValue)?
            };
        }
        Value::Array(values) => {
            for value in values {
                normalize_value(value)?;
            }
        }
        Value::Object(fields) => {
            for value in fields.values_mut() {
                normalize_value(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}
