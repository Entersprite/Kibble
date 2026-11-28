use super::super::{
    conversation_id,
    labels::{Requests, failure},
    proto,
    recovery::build_header,
};
use super::GroupView;
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{records::equivalent, refusal},
    },
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{string::String, vec};

pub(super) const GENERATE: &str = "generateEmail";
pub(super) const DELIVERY: &str = "setEmailDelivery";

pub(super) enum Change {
    Generate,
    Delivery(bool),
}

impl Change {
    pub fn action(&self) -> &'static str {
        match self {
            Self::Generate => GENERATE,
            Self::Delivery(_) => DELIVERY,
        }
    }

    pub async fn prepare(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        group: &DynamicMessage,
        id: &str,
        view: &GroupView,
    ) -> Result<Write, OperationFailure> {
        require_space(view)?;
        let current = read(requests, group, id).await?;
        match (self, current.entry) {
            (Self::Generate, None) if current.can_generate => Ok(Write::Generate),
            (Self::Delivery(enabled), Some(mut entry)) if entry.delivery().is_some() => {
                let setting = if *enabled { 2 } else { 1 };
                entry.details.set_field_by_number(3, Wire::I32(setting));
                let mask = proto::build(
                    "SpaceEmailFieldMask",
                    [(
                        1,
                        Wire::List(vec![Wire::String(
                            "emailable_space_details.email_delivery_setting".into(),
                        )]),
                    )],
                );
                let request = proto::build(
                    "UpdateSpaceEmailRequest",
                    [
                        (1, Wire::Message(build_header())),
                        (2, Wire::Message(group.clone())),
                        (3, Wire::String(entry.address.clone())),
                        (4, Wire::Message(entry.details)),
                        (5, Wire::Message(mask)),
                    ],
                );
                Ok(Write::Delivery {
                    request,
                    address: entry.address,
                    enabled: *enabled,
                })
            }
            _ => Err(unsupported()),
        }
    }
}

pub(super) enum Write {
    Generate,
    Delivery {
        request: DynamicMessage,
        address: String,
        enabled: bool,
    },
}

impl Write {
    pub async fn send(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        group: &DynamicMessage,
        id: &str,
    ) -> Result<(), OperationFailure> {
        let generated;
        let (address, delivery) = match self {
            Self::Generate => {
                let response = requests
                    .call(
                        "generate_space_email",
                        "GenerateSpaceEmailResponse",
                        read_request(group),
                        false,
                    )
                    .await?;
                generated = addressed(response, id)?
                    .entry
                    .ok_or_else(unconfirmed)?
                    .address;
                (generated.as_str(), None)
            }
            Self::Delivery {
                request,
                address,
                enabled,
            } => {
                let mut response = requests
                    .call(
                        "update_emailable_space_details",
                        "UpdateSpaceEmailResponse",
                        request.clone(),
                        false,
                    )
                    .await?;
                let Some(Wire::Message(details)) = response.take_field_by_number(1) else {
                    return Err(unconfirmed());
                };
                let entry = Entry::decode(details)?;
                if entry.address != *address || entry.delivery() != Some(*enabled) {
                    return Err(unconfirmed());
                }
                (address.as_str(), Some(*enabled))
            }
        };
        let confirmed = read(requests, group, id)
            .await?
            .entry
            .ok_or_else(unconfirmed)?;
        if confirmed.address == address
            && delivery.is_none_or(|value| confirmed.delivery() == Some(value))
        {
            Ok(())
        } else {
            Err(unconfirmed())
        }
    }
}

pub(super) async fn get(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
    view: &GroupView,
) -> Result<Value, OperationFailure> {
    require_space(view)?;
    let list = read(requests, group, id).await?;
    Ok(json!({
        "address":list.entry.as_ref().map(|entry| entry.address.as_str()),
        "deliveryEnabled":list.entry.as_ref().and_then(Entry::delivery),
        "canGenerate":list.entry.is_none() && list.can_generate && view.actions.contains(GENERATE),
        "canChangeDelivery":list.entry.is_some() && view.actions.contains(DELIVERY),
        "canDelete":false
    }))
}

struct List {
    entry: Option<Entry>,
    can_generate: bool,
}

struct Entry {
    address: String,
    details: DynamicMessage,
}

impl Entry {
    fn decode(details: DynamicMessage) -> Result<Self, OperationFailure> {
        // Keep the full protobuf, including fields outside the current schema,
        // so the delivery-setting request changes only that field.
        let address = match details.get_field_by_number(1).as_deref() {
            Some(Wire::String(address))
                if !address.is_empty() && address.encode_utf16().count() <= 320 =>
            {
                address.clone()
            }
            _ => return Err(super::wire::decoding()),
        };
        Ok(Self { address, details })
    }

    fn delivery(&self) -> Option<bool> {
        match self.details.get_field_by_number(3).as_deref() {
            Some(Wire::I32(1)) => Some(false),
            Some(Wire::I32(2)) => Some(true),
            _ => None,
        }
    }
}

async fn read(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
) -> Result<List, OperationFailure> {
    addressed(
        requests
            .call(
                "list_emailable_space_details",
                "ListSpaceEmailResponse",
                read_request(group),
                false,
            )
            .await?,
        id,
    )
}

fn addressed(mut response: DynamicMessage, id: &str) -> Result<List, OperationFailure> {
    let decoding = super::wire::decoding;
    let Some(Wire::Message(group)) = response.take_field_by_number(1) else {
        return Err(decoding());
    };
    let group = proto::fields(group).map_err(|_| decoding())?;
    if !conversation_id(&Fields::new(&group)).is_some_and(|actual| equivalent(&actual, id)) {
        return Err(decoding());
    }
    let entry = match response.take_field_by_number(2) {
        Some(Wire::List(mut rows)) if rows.len() == 1 => match rows.pop() {
            Some(Wire::Message(details)) => Some(Entry::decode(details)?),
            _ => return Err(decoding()),
        },
        Some(Wire::List(rows)) if rows.is_empty() => None,
        None => None,
        _ => return Err(decoding()),
    };
    let can_generate = response.get_field_by_number(3).as_deref() == Some(&Wire::Bool(true));
    Ok(List {
        entry,
        can_generate,
    })
}

fn read_request(group: &DynamicMessage) -> DynamicMessage {
    proto::build(
        "ListSpaceEmailRequest",
        [
            (1, Wire::Message(group.clone())),
            (100, Wire::Message(build_header())),
        ],
    )
}

fn require_space(view: &GroupView) -> Result<(), OperationFailure> {
    if joined_space(view) {
        Ok(())
    } else {
        Err(unsupported())
    }
}

pub(super) fn joined_space(view: &GroupView) -> bool {
    view.group.state == 2 && view.conversation["kind"] == "space"
}

fn unconfirmed() -> OperationFailure {
    failure("operationUnknown")
}

fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}
