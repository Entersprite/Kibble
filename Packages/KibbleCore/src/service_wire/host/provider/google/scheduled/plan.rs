use super::super::{
    labels::Requests,
    proto,
    unsent::{
        Address,
        wire::{Record, update_mask},
    },
    writes::{WriteContext, reference_header, scheduled_forward},
};
use super::{invalid, wire};
use crate::{
    channel_http::CookieStore,
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{
            provider::{fields::Fields, forward::ForwardAddress},
            provider_failure,
            records::equivalent,
            refusal,
            runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::Value;
use std::{string::String, vec::Vec};

pub(super) struct Plan {
    pub(super) header: DynamicMessage,
    pub(super) record: DynamicMessage,
    pub(super) mask: Option<DynamicMessage>,
    pub(super) expected: Expected,
}

pub(super) struct Expected {
    text: Option<String>,
    time: Option<DateTime<Utc>>,
    uploads: Vec<String>,
    reference: Option<DynamicMessage>,
}

pub(super) async fn new_plan<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    command: &Value,
    address: &Address,
    id: DynamicMessage,
    time: DateTime<Utc>,
    converting: bool,
) -> Result<Plan, OperationFailure> {
    let (text, annotations) = prepare_content(session, command).await?;
    let uploads = wire::upload_ids(&annotations);
    let fields = Fields::new(command).map_err(|_| invalid())?;
    let target = match ForwardAddress::from_command(fields).map_err(|_| invalid())? {
        Some(source) => Some(
            scheduled_forward(session, source)
                .await
                .ok_or_else(wire::decoding)?,
        ),
        None => WriteContext::scheduled_quote(fields, &address.conversation).ok_or_else(invalid)?,
    };
    let header = if converting {
        reference_header(None)
    } else {
        reference_header(target.as_ref())
    };
    let reference = target
        .map(|mut target| wire::stored_reference(&mut target).ok_or_else(invalid))
        .transpose()?;
    let record = proto::build(
        "UnsentMessage",
        [
            (1, Wire::Message(id)),
            (4, Wire::String(text.clone())),
            (5, Wire::List(annotations)),
            (7, Wire::I32(1)),
            (8, Wire::Message(wire::delivery(time))),
        ]
        .into_iter()
        .chain(reference.map(|value| (6, Wire::Message(value))))
        .chain((!converting).then_some((9, Wire::String(String::new())))),
    );
    Ok(Plan {
        header,
        mask: converting.then(|| wire::delivery_mask(&[4, 5, 6, 7])),
        expected: Expected {
            text: Some(text),
            time: Some(time),
            uploads,
            reference: wire::expected_reference(&record),
        },
        record,
    })
}

pub(super) async fn edit_plan<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    command: &Value,
    id: DynamicMessage,
    current: Record,
) -> Result<Plan, OperationFailure> {
    let view = wire::View::decode(&current)?.value;
    let quote = &command["content"]["quote"];
    if view["canEditBody"] != true
        || (!quote.is_null() && quote["id"] != view["body"]["content"]["quote"]["id"])
    {
        return Err(refusal(Failure::UnsupportedOperation));
    }
    let (text, mut annotations) = prepare_content(session, command).await?;
    let current_uploads = wire::editable_uploads(&current.wire);
    if text.trim().is_empty() && view["isForward"] != true && current_uploads.is_empty() {
        return Err(invalid());
    }
    let uploads = wire::upload_ids(&current_uploads);
    annotations.extend(current_uploads);
    Ok(Plan {
        header: reference_header(None),
        record: proto::build(
            "UnsentMessage",
            [
                (1, Wire::Message(id)),
                (4, Wire::String(text.clone())),
                (5, Wire::List(annotations)),
            ],
        ),
        mask: Some(update_mask(&[4, 5], None)),
        expected: Expected {
            text: Some(text),
            time: None,
            uploads,
            reference: wire::expected_reference(&current.wire),
        },
    })
}

pub(super) fn move_plan(id: DynamicMessage, current: Record, time: DateTime<Utc>) -> Plan {
    Plan {
        header: reference_header(None),
        record: proto::build(
            "UnsentMessage",
            [
                (1, Wire::Message(id)),
                (8, Wire::Message(wire::delivery(time))),
            ],
        ),
        mask: Some(wire::delivery_mask(&[])),
        expected: Expected {
            text: None,
            time: Some(time),
            uploads: wire::upload_ids(&wire::editable_uploads(&current.wire)),
            reference: wire::expected_reference(&current.wire),
        },
    }
}

async fn prepare_content<C: CookieStore>(
    session: &mut Requests<'_, '_, C>,
    command: &Value,
) -> Result<(String, Vec<Wire>), OperationFailure> {
    let mut context = session
        .scope
        .write_context(command, now())
        .map_err(|_| provider_failure())?;
    context
        .resolve_mentions(
            session.api,
            session.cookies,
            session.shutdown.clone(),
            session.scope.xsrf_token,
        )
        .await;
    let fields = Fields::new(command).map_err(|_| invalid())?;
    let annotations = context.scheduled_annotations(fields).ok_or_else(invalid)?;
    Ok((
        fields.text("text").map_err(|_| invalid())?.into(),
        annotations,
    ))
}

impl Expected {
    pub(super) fn confirms(&self, record: &Record) -> Result<Value, OperationFailure> {
        let view = wire::View::decode(record)?;
        if self.text.as_deref().is_some_and(|text| {
            view.value["body"]["text"]
                .as_str()
                .is_none_or(|current| !equivalent(current, text))
        }) || self.time.is_some_and(|time| {
            (view.delivery_time - time)
                .num_nanoseconds()
                .is_none_or(|nanos| nanos.unsigned_abs() > 1_000_000)
        }) || wire::upload_ids(&wire::editable_uploads(&record.wire)) != self.uploads
            || wire::expected_reference(&record.wire) != self.reference
        {
            return Err(wire::decoding());
        }
        Ok(view.value)
    }
}
