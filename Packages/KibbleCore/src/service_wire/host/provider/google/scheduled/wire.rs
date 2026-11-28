use super::super::{
    labels::Requests,
    message_address, proto,
    unsent::wire::{Collection, Record, composed, message_field, timestamp, update_mask},
    writes::{group_id, message_info, parent, reference_header},
};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service_wire::{OperationFailure, encode_deadline},
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};
use unicode_segmentation::UnicodeSegmentation;

pub(super) struct View {
    pub value: Value,
    pub delivery_time: DateTime<Utc>,
}

impl View {
    pub fn decode(record: &Record) -> Result<Self, OperationFailure> {
        let values = proto::fields(record.wire.clone()).map_err(|_| decoding())?;
        let row = Fields::new(&values);
        let delivery = row.nested(8).ok_or_else(decoding)?;
        let delivery_time = delivery
            .nested(1)
            .and_then(|time| timestamp(&time, true))
            .ok_or_else(decoding)?;
        let composed = composed(&row, &record.address).ok_or_else(decoding)?;
        let annotations = row.repeated(5);
        let names: Vec<_> = annotations
            .iter()
            .filter_map(|annotation| {
                let (field, upload) =
                    annotation.oneof(&[4, 5, 6, 7, 8, 10, 11, 12, 14, 15, 16, 26])?;
                if field != 10 {
                    return None;
                }
                upload.text(1).filter(|token| !token.is_empty())?;
                Some(upload.text(3).filter(|name| !name.is_empty()).map_or_else(
                    || String::from("Attachment"),
                    |name| name.graphemes(true).take(256).collect(),
                ))
            })
            .take(16)
            .collect();
        let forward = row.nested(6).is_some_and(|reference| {
            reference.integer(15) == Some(2)
                && reference
                    .nested(1)
                    .as_ref()
                    .and_then(message_address)
                    .is_some_and(|(_, _, thread)| !thread.is_empty())
        });
        let understood = row.nested(6).is_none_or(|reference| {
            matches!(reference.integer(15).unwrap_or_default(), 0 | 1) || forward
        });
        let can_edit = understood
            && composed.known_formats
            && composed.known_annotations + editable_uploads(&record.wire).len()
                == annotations.len();
        let mut id = record.address.value();
        id["queueID"] = json!(record.id);
        let mut value = json!({"id":id,"body":composed.body,
            "deliveryTime":encode_deadline(delivery_time).map_err(|_| decoding())?,
            "deliveryFailed":delivery.integer(2)==Some(2),"canEditBody":can_edit});
        if !names.is_empty() {
            value["attachmentNames"] = json!(names);
        }
        if forward {
            value["isForward"] = json!(true);
        }
        Ok(Self {
            value,
            delivery_time,
        })
    }
}

pub(super) fn annotations(message: &DynamicMessage) -> Vec<Wire> {
    match message
        .get_field_by_number(5)
        .map(|value| value.into_owned())
    {
        Some(Wire::List(annotations)) => annotations,
        _ => Vec::new(),
    }
}

pub(super) fn editable_uploads(message: &DynamicMessage) -> Vec<Wire> {
    annotations(message)
        .into_iter()
        .filter(|annotation| {
            let Wire::Message(annotation) = annotation else {
                return false;
            };
            annotation.get_field_by_number(1).as_deref() == Some(&Wire::EnumNumber(13))
                && annotation.get_field_by_number(2).as_deref() == Some(&Wire::I32(0))
                && annotation.get_field_by_number(3).as_deref() == Some(&Wire::I32(0))
                && upload_id(annotation).is_some()
        })
        .collect()
}

pub(super) fn upload_ids(annotations: &[Wire]) -> Vec<String> {
    annotations
        .iter()
        .filter_map(|annotation| {
            let Wire::Message(annotation) = annotation else {
                return None;
            };
            upload_id(annotation)
        })
        .collect()
}

fn upload_id(annotation: &DynamicMessage) -> Option<String> {
    let upload = message_field(annotation, 10)?;
    match upload.get_field_by_number(1)?.into_owned() {
        Wire::String(id) if !id.is_empty() => Some(id),
        _ => None,
    }
}

pub(super) fn delivery(time: DateTime<Utc>) -> DynamicMessage {
    let time = proto::build(
        "ComGoogleProtobufTimestamp",
        [
            (1, Wire::I64(time.timestamp())),
            (2, Wire::I32(time.timestamp_subsec_nanos() as i32)),
        ],
    );
    proto::build("UnsentMessageDelivery", [(1, Wire::Message(time))])
}

pub(super) fn delivery_mask(fields: &[i32]) -> DynamicMessage {
    let nested = proto::build(
        "UnsentMessageUpdateMask.NestedField",
        [
            (1, Wire::I32(8)),
            (2, Wire::Message(update_mask(&[1], None))),
        ],
    );
    update_mask(fields, Some(nested))
}

pub(super) fn expected_reference(record: &DynamicMessage) -> Option<DynamicMessage> {
    message_field(record, 6).and_then(|reference| message_field(&reference, 1))
}

pub(super) fn stored_reference(reply: &mut DynamicMessage) -> Option<DynamicMessage> {
    let id = reply.take_field_by_number(1)?;
    let kind = reply.take_field_by_number(4).unwrap_or(Wire::I32(1));
    Some(proto::build(
        "UnsentMessageReference",
        [(1, id), (15, kind)]
            .into_iter()
            .chain(reply.take_field_by_number(2).map(|time| (2, time))),
    ))
}

pub(super) async fn send_now<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    record: &Record,
    id: DynamicMessage,
) -> Result<Value, OperationFailure> {
    let address = &record.address;
    let mut quote = None;
    if let Some(mut reference) = message_field(&record.wire, 6) {
        let target_id = reference.take_field_by_number(1).ok_or_else(decoding)?;
        let Wire::Message(target) = &target_id else {
            return Err(decoding());
        };
        if !matches!(target.get_field_by_number(2).as_deref(), Some(Wire::String(id)) if !id.is_empty())
        {
            return Err(decoding());
        }
        quote = Some(proto::build(
            "SendReplyTarget",
            [(1, target_id)]
                .into_iter()
                .chain(reference.take_field_by_number(2).map(|time| (2, time)))
                .chain(reference.take_field_by_number(15).map(|kind| (4, kind))),
        ));
    }
    let header = reference_header(quote.as_ref());
    let mut info = message_info(quote);
    info.set_field_by_number(5, Wire::Message(id));
    let text = record
        .wire
        .get_field_by_number(4)
        .ok_or_else(decoding)?
        .into_owned();
    let fields = [
        (2, text),
        (3, Wire::List(annotations(&record.wire))),
        (100, Wire::Message(header)),
    ];
    if let Some(thread) = &address.thread {
        let parent = parent(&address.conversation, thread).ok_or_else(decoding)?;
        let request = proto::build(
            "CreateMessageRequest",
            fields.into_iter().chain([
                (1, Wire::Message(parent.clone())),
                (6, Wire::String(record.id.clone())),
                (7, Wire::Message(info)),
            ]),
        );
        let response = session
            .call("create_message", "CreateMessageResponse", request, false)
            .await?;
        let posted = message_field(&response, 1)
            .and_then(|message| message_field(&message, 1))
            .ok_or_else(decoding)?;
        if message_field(&posted, 1) != Some(parent)
            || posted.get_field_by_number(2).as_deref() != Some(&Wire::String(record.id.clone()))
        {
            return Err(decoding());
        }
    } else {
        let group = group_id(&address.conversation).ok_or_else(decoding)?;
        let request = proto::build(
            "CreateTopicRequest",
            fields.into_iter().chain([
                (5, Wire::Message(group.clone())),
                (7, Wire::String(record.id.clone())),
                (8, Wire::Bool(true)),
                (9, Wire::Message(info)),
            ]),
        );
        let response = session
            .call("create_topic", "CreateTopicResponse", request, false)
            .await?;
        let posted = message_field(&response, 1)
            .and_then(|topic| message_field(&topic, 1))
            .ok_or_else(decoding)?;
        if message_field(&posted, 3).is_some_and(|id| id != group)
            || posted.get_field_by_number(2).as_deref() != Some(&Wire::String(record.id.clone()))
        {
            return Err(decoding());
        }
    }
    Ok(json!({}))
}

pub(super) fn decoding() -> OperationFailure {
    Collection::Scheduled(None).decoding()
}
