//! PBLite values for native provider translation. Number literals retain the
//! precision required by provider revisions and message timestamps.

use crate::{
    decimal::{channel_integer, channel_opaque_integer},
    json::{Cursor, Kind, ScanError, Token},
};
use serde_json::Value as Json;
use std::{borrow::Cow, collections::BTreeMap, string::ToString, vec::Vec};

const DEPTH_LIMIT: usize = 512;

pub(super) enum Value<'a> {
    Null,
    Bool(bool),
    Number(&'a [u8]),
    Integer(i64),
    Text(Cow<'a, str>),
    Array(Vec<Value<'a>>),
    Object(BTreeMap<Cow<'a, str>, Value<'a>>),
}

impl<'a> Value<'a> {
    pub fn parse(input: &'a [u8]) -> Result<Self, ScanError> {
        let mut cursor = Cursor::for_channel_host(input);
        let result = Self::read(&mut cursor, input, 0)?;
        cursor.finish()?;
        Ok(result)
    }

    fn read(cursor: &mut Cursor<'a>, input: &'a [u8], depth: usize) -> Result<Self, ScanError> {
        if cursor.take(b'[') {
            ensure_container_depth(depth)?;
            let mut items = Vec::new();
            cursor.items(b']', |cursor, _| {
                items.push(Self::read(cursor, input, depth + 1)?);
                Ok(())
            })?;
            return Ok(Self::Array(items));
        }
        if cursor.take(b'{') {
            ensure_container_depth(depth)?;
            let mut items = BTreeMap::new();
            cursor.items(b'}', |cursor, _| {
                let key = string(input, cursor.value(depth + 1)?)?;
                cursor.require(b':')?;
                let value = Self::read(cursor, input, depth + 1)?;
                items.entry(key).or_insert(value);
                Ok(())
            })?;
            return Ok(Self::Object(items));
        }
        let token = cursor.value(depth)?;
        match token.kind {
            Kind::Null => Ok(Self::Null),
            Kind::String { .. } => Ok(Self::Text(string(input, token)?)),
            Kind::Number(_) => Ok(Self::Number(input.get(token.range).ok_or(ScanError)?)),
            Kind::Other => match input.get(token.range) {
                Some(b"true") => Ok(Self::Bool(true)),
                Some(b"false") => Ok(Self::Bool(false)),
                _ => Err(ScanError),
            },
        }
    }

    pub fn array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn member(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(items) => items.get(key),
            _ => None,
        }
    }

    /// WebChannel envelopes prefer their trailing dictionary even if the
    /// positional representation also supplies that field.
    pub fn envelope_field(&self, number: usize) -> Option<&Self> {
        let key = number.to_string();
        if let Some(items) = self.array() {
            return items
                .last()
                .and_then(|item| item.member(&key))
                .or_else(|| present(items.get(number.checked_sub(1)?)));
        }
        self.member(&key)
    }

    /// Conversation actions read their positional field before consulting
    /// the trailing dictionary.
    pub fn positional_field(&self, number: usize) -> Option<&Self> {
        if let Some(items) = self.array() {
            if let Some(value) = present(items.get(number.checked_sub(1)?)) {
                return Some(value);
            }
        }
        self.envelope_field(number)
    }

    pub fn number(&self) -> Option<i64> {
        match self {
            Self::Number(value) => channel_integer(value),
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    pub fn integer(&self) -> Option<i64> {
        self.text()
            .and_then(|value| value.parse().ok())
            .or_else(|| self.number())
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value.as_ref()),
            _ => None,
        }
    }

    pub fn boolean(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::Integer(value) => Some(*value != 0),
            Self::Number(value) => serde_json::from_slice::<f64>(value)
                .ok()
                .map(|value| value != 0.0),
            _ => None,
        }
    }

    pub fn json(&self) -> Result<Json, ScanError> {
        Ok(match self {
            Self::Null => Json::Null,
            Self::Bool(value) => Json::Bool(*value),
            Self::Number(value) => opaque_number(value)?,
            Self::Integer(value) => Json::Number((*value).into()),
            Self::Text(value) => Json::String(value.to_string()),
            Self::Array(items) => {
                Json::Array(items.iter().map(Self::json).collect::<Result<_, _>>()?)
            }
            Self::Object(items) => Json::Object(
                items
                    .iter()
                    .map(|(key, value)| Ok((key.to_string(), value.json()?)))
                    .collect::<Result<_, _>>()?,
            ),
        })
    }
}

fn opaque_number(literal: &[u8]) -> Result<Json, ScanError> {
    let number = serde_json::from_slice::<serde_json::Number>(literal).map_err(|_| ScanError)?;
    if let Some(integer) = channel_opaque_integer(literal, &number) {
        let rounded = integer as f64;
        if rounded as i128 != integer {
            return Ok(Json::String(integer.to_string()));
        }
        return serde_json::Number::from_f64(rounded)
            .map(Json::Number)
            .ok_or(ScanError);
    }
    Ok(Json::Number(number))
}

fn present<'p, 'a>(value: Option<&'p Value<'a>>) -> Option<&'p Value<'a>> {
    value.filter(|item| !matches!(item, Value::Null))
}

fn ensure_container_depth(depth: usize) -> Result<(), ScanError> {
    (depth < DEPTH_LIMIT).then_some(()).ok_or(ScanError)
}

fn string(input: &[u8], token: Token) -> Result<Cow<'_, str>, ScanError> {
    let raw = input.get(token.range).ok_or(ScanError)?;
    match token.kind {
        Kind::String { escaped: false } => core::str::from_utf8(&raw[1..raw.len() - 1])
            .map(Cow::Borrowed)
            .map_err(|_| ScanError),
        Kind::String { escaped: true } => serde_json::from_slice(raw)
            .map(Cow::Owned)
            .map_err(|_| ScanError),
        _ => Err(ScanError),
    }
}

/// A protobuf message may repeat a singular field in the positional and
/// trailing layouts. Scalars use the last compatible value. Nested messages
/// merge in decode order, and a later oneof member replaces the earlier one.
pub(super) struct Fields<'p, 'a>(Vec<(usize, &'p Value<'a>)>);

impl<'p, 'a> Fields<'p, 'a> {
    pub fn new(value: &'p Value<'a>) -> Self {
        let mut fields = Self(Vec::new());
        fields.append(value);
        fields
    }

    pub fn with_dictionary(value: &'p Value<'a>) -> Self {
        if let Value::Object(extra) = value {
            let mut result = Self(Vec::new());
            result.append_extra(extra);
            result
        } else {
            Self::new(value)
        }
    }

    fn append(&mut self, value: &'p Value<'a>) {
        let Some(items) = value.array() else { return };
        let items = if matches!(items.last(), Some(Value::Object(_))) {
            &items[..items.len() - 1]
        } else {
            items
        };
        self.0.extend(
            items
                .iter()
                .enumerate()
                .filter_map(|(index, value)| present(Some(value)).map(|value| (index + 1, value))),
        );
        let Some(Value::Object(extra)) = value.array().and_then(|items| items.last()) else {
            return;
        };
        self.append_extra(extra);
    }

    fn append_extra(&mut self, extra: &'p BTreeMap<Cow<'a, str>, Value<'a>>) {
        let mut numbered: Vec<_> = extra
            .iter()
            .filter_map(|(key, value)| Some((key.parse::<usize>().ok()?, present(Some(value))?)))
            .collect();
        numbered.sort_by_key(|(index, _)| *index);
        self.0.extend(numbered);
    }

    #[cfg(feature = "service-host")]
    pub fn has_unexpected(&self, allowed: &[usize]) -> bool {
        self.0.iter().any(|(number, _)| !allowed.contains(number))
    }

    pub fn values(&self, number: usize) -> impl DoubleEndedIterator<Item = &'p Value<'a>> + '_ {
        self.0
            .iter()
            .filter_map(move |(field, value)| (*field == number).then_some(*value))
    }

    pub fn text(&self, number: usize) -> Option<&'p str> {
        self.values(number).rev().find_map(Value::text)
    }

    pub fn integer(&self, number: usize) -> Option<i64> {
        self.values(number).rev().find_map(Value::integer)
    }

    pub fn integer_in(&self, number: usize, range: core::ops::RangeInclusive<i64>) -> Option<i64> {
        self.values(number)
            .rev()
            .filter_map(Value::integer)
            .find(|value| range.contains(value))
    }

    pub fn boolean(&self, number: usize) -> Option<bool> {
        self.values(number).rev().find_map(Value::boolean)
    }

    pub fn nested(&self, number: usize) -> Option<Self> {
        let mut values = self.values(number).filter(|value| value.array().is_some());
        let mut nested = Self::new(values.next()?);
        for value in values {
            nested.append(value);
        }
        Some(nested)
    }

    pub fn repeated(&self, number: usize) -> Vec<Self> {
        let mut decoded = Vec::new();
        for value in self.values(number) {
            if let Some(items) = value.array() {
                decoded.extend(items.iter().map(Self::new));
            } else {
                decoded.clear();
            }
        }
        decoded
    }

    pub fn oneof(&self, members: &[usize]) -> Option<(usize, Self)> {
        let mut current = None;
        for &(field, value) in &self.0 {
            if !members.contains(&field) || value.array().is_none() {
                continue;
            }
            match &mut current {
                Some((previous, fields)) if *previous == field => Self::append(fields, value),
                _ => current = Some((field, Self::new(value))),
            }
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_numbers_keep_inexact_typed_integers_and_the_unsigned_decimal_fallback() {
        assert_eq!(
            Value::parse(b"18446744073709551615")
                .unwrap()
                .json()
                .unwrap(),
            Json::String("18446744073709551615".into())
        );
        let slow = Value::parse(b"18446744073709551615.0")
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(slow.as_f64(), Some(18_446_744_073_709_551_616.0));
    }
}
