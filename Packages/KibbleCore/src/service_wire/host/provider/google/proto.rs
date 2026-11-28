use crate::pblite::Value;
use base64::{Engine, engine::general_purpose::STANDARD};
use prost_reflect::{
    DescriptorPool, DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, ReflectMessage,
    Syntax, Value as WireValue,
    prost::encoding::{self, DecodeContext, WireType},
};
use std::{borrow::Cow, collections::BTreeMap, string::ToString, sync::LazyLock, vec, vec::Vec};

static SCHEMA: LazyLock<DescriptorPool> = LazyLock::new(|| {
    DescriptorPool::decode(include_bytes!(concat!(env!("OUT_DIR"), "/googlechat.pb")).as_slice())
        .expect("compiled Google Chat schema")
});

#[derive(Debug)]
pub(super) struct ProtobufError;

pub(super) fn build(
    name: &str,
    values: impl IntoIterator<Item = (u32, WireValue)>,
) -> DynamicMessage {
    let mut message = DynamicMessage::new(descriptor(name));
    for (field, value) in values {
        message
            .try_set_field_by_number(field, value)
            .expect("Google Chat request matches the compiled schema");
    }
    message
}

pub(super) fn decode(name: &str, bytes: &[u8]) -> Result<DynamicMessage, ProtobufError> {
    let descriptor = descriptor(name);
    let normalized = typed_fields(&descriptor, bytes, 0)?;
    DynamicMessage::decode(descriptor, normalized.as_ref()).map_err(|_| ProtobufError)
}

fn descriptor(name: &str) -> MessageDescriptor {
    SCHEMA
        .get_message_by_name(name)
        .expect("Google Chat message exists in the compiled schema")
}

// The Google schema is proto2. A closed enum keeps an earlier known value
// when a later occurrence carries an unrecognized number. A mismatched wire
// type is also unknown to the typed decoder. The original provider bytes
// remain available to callers that preserve unknown fields verbatim.
fn typed_fields<'a>(
    message: &MessageDescriptor,
    bytes: &'a [u8],
    depth: usize,
) -> Result<Cow<'a, [u8]>, ProtobufError> {
    if depth >= 100 {
        return Err(ProtobufError);
    }
    let mut input = bytes;
    let mut sanitized: Option<Vec<_>> = None;
    while !input.is_empty() {
        let start = input;
        let (number, wire) = encoding::decode_key(&mut input).map_err(|_| ProtobufError)?;
        let field = message.get_field(number);
        let replacement = match (wire, field.as_ref().map(|field| field.kind())) {
            (WireType::Varint, Some(Kind::Enum(kind)))
                if kind.parent_file().syntax() == Syntax::Proto2 =>
            {
                let number = encoding::decode_varint(&mut input).map_err(|_| ProtobufError)? as i32;
                kind.get_value(number).is_none().then(Vec::new)
            }
            (WireType::LengthDelimited, Some(Kind::Enum(kind)))
                if field.as_ref().is_some_and(|field| field.is_list())
                    && kind.parent_file().syntax() == Syntax::Proto2 =>
            {
                let packed = take_payload(&mut input)?;
                let mut values = packed;
                let mut filtered = Vec::new();
                while !values.is_empty() {
                    let start = values;
                    let value = encoding::decode_varint(&mut values).map_err(|_| ProtobufError)?;
                    if kind.get_value(value as i32).is_some() {
                        filtered.extend_from_slice(&start[..start.len() - values.len()]);
                    }
                }
                (filtered.len() != packed.len()).then(|| delimited(number, &filtered))
            }
            (WireType::LengthDelimited, Some(Kind::Message(child))) => {
                let body = take_payload(&mut input)?;
                match typed_fields(&child, body, depth + 1)? {
                    Cow::Borrowed(_) => None,
                    Cow::Owned(updated) => Some(delimited(number, &updated)),
                }
            }
            _ => {
                encoding::skip_field(wire, number, &mut input, DecodeContext::default())
                    .map_err(|_| ProtobufError)?;
                field
                    .filter(|field| !matches_wire(field, wire))
                    .map(|_| Vec::new())
            }
        };
        if let Some(replacement) = replacement {
            sanitized
                .get_or_insert_with(|| bytes[..bytes.len() - start.len()].to_vec())
                .extend_from_slice(&replacement);
        } else if let Some(sanitized) = &mut sanitized {
            sanitized.extend_from_slice(&start[..start.len() - input.len()]);
        }
    }
    Ok(sanitized.map_or(Cow::Borrowed(bytes), Cow::Owned))
}

fn matches_wire(field: &FieldDescriptor, wire: WireType) -> bool {
    let expected = match field.kind() {
        Kind::Double | Kind::Fixed64 | Kind::Sfixed64 => WireType::SixtyFourBit,
        Kind::Float | Kind::Fixed32 | Kind::Sfixed32 => WireType::ThirtyTwoBit,
        Kind::String | Kind::Bytes | Kind::Message(_) => WireType::LengthDelimited,
        _ => WireType::Varint,
    };
    wire == expected || (wire == WireType::LengthDelimited && field.is_list())
}

fn take_payload<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], ProtobufError> {
    let length = encoding::decode_varint(input).map_err(|_| ProtobufError)?;
    let length = usize::try_from(length).map_err(|_| ProtobufError)?;
    let (payload, rest) = input.split_at_checked(length).ok_or(ProtobufError)?;
    *input = rest;
    Ok(payload)
}

#[cfg(feature = "provider-http")]
pub(super) fn repeated_parts(mut input: &[u8], target: u32) -> Result<Vec<&[u8]>, ProtobufError> {
    let mut parts = Vec::new();
    while !input.is_empty() {
        let (tag, kind) = encoding::decode_key(&mut input).map_err(|_| ProtobufError)?;
        if tag == target && kind == WireType::LengthDelimited {
            parts.push(take_payload(&mut input)?);
        } else {
            encoding::skip_field(kind, tag, &mut input, DecodeContext::default())
                .map_err(|_| ProtobufError)?;
        }
    }
    Ok(parts)
}

#[cfg(feature = "provider-http")]
pub(super) fn lost_event_fields(event: &DynamicMessage, raw: &[u8]) -> Result<bool, ProtobufError> {
    use prost_reflect::ReflectMessage;

    fn has_unknown_fields(message: &DynamicMessage) -> bool {
        fn has_unknown_value(value: &WireValue) -> bool {
            match value {
                WireValue::Message(message) => has_unknown_fields(message),
                WireValue::List(values) => values.iter().any(has_unknown_value),
                _ => false,
            }
        }
        message.unknown_fields().next().is_some()
            || message.fields().any(|(_, value)| has_unknown_value(value))
    }
    Ok(has_unknown_fields(event)
        || matches!(typed_fields(&event.descriptor(), raw, 0)?, Cow::Owned(_)))
}

fn delimited(number: u32, bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    encoding::encode_key(number, WireType::LengthDelimited, &mut output);
    encoding::encode_varint(bytes.len() as u64, &mut output);
    output.extend_from_slice(bytes);
    output
}

/// Represent typed provider data using the field accessors already used by
/// the PBLite translator. This keeps binary reads and channel events on one
/// message mapper, with no JSON serialization round trip.
pub(super) fn fields(mut message: DynamicMessage) -> Result<Value<'static>, ProtobufError> {
    // These typed messages authorize actions. Their semantic fields are
    // insufficient when the provider also supplied unrecognized data.
    let has_unknown = matches!(
        message.descriptor().name(),
        "JAddOnsOnClick" | "JAddOnsFormAction" | "ActionParameter" | "UserId"
    ) && message.unknown_fields().next().is_some();
    let mut values = message
        .take_fields()
        .map(|(field, value)| Ok((Cow::Owned(field.number().to_string()), field_value(value)?)))
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    if has_unknown {
        values.insert(Cow::Borrowed("0"), Value::Bool(true));
    }
    Ok(Value::Array(vec![Value::Object(values)]))
}

fn field_value(value: WireValue) -> Result<Value<'static>, ProtobufError> {
    Ok(match value {
        WireValue::Bool(value) => Value::Bool(value),
        WireValue::I32(value) | WireValue::EnumNumber(value) => Value::Integer(value.into()),
        WireValue::I64(value) => Value::Integer(value),
        WireValue::U32(value) => Value::Integer(value.into()),
        WireValue::U64(value) => match i64::try_from(value) {
            Ok(value) => Value::Integer(value),
            Err(_) => Value::Text(Cow::Owned(value.to_string())),
        },
        WireValue::F32(value) => Value::Text(Cow::Owned(value.to_string())),
        WireValue::F64(value) => Value::Text(Cow::Owned(value.to_string())),
        WireValue::String(value) => Value::Text(Cow::Owned(value)),
        WireValue::Bytes(value) => Value::Text(Cow::Owned(STANDARD.encode(value))),
        WireValue::Message(message) => fields(message)?,
        WireValue::List(values) => Value::Array(
            values
                .into_iter()
                .map(field_value)
                .collect::<Result<_, _>>()?,
        ),
        WireValue::Map(_) => return Err(ProtobufError),
    })
}
