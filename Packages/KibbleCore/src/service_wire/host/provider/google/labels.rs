use super::{GoogleLiveSession, proto, recovery::build_header, writes::topic_id};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    service_wire::{
        OperationFailure,
        host::{
            provider::{fields::Fields, message},
            records::identity,
        },
    },
    storage::{Error, Storage},
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{collections::BTreeSet, vec, vec::Vec};
use tokio::sync::watch;

const MAX_REPLY: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Label {
    Pin,
    Star,
}

pub(super) fn address(conversation: &str, thread: &str, message: &str) -> Option<DynamicMessage> {
    Some(proto::build(
        "MessageId",
        [
            (1, Wire::Message(parent(topic_id(conversation, thread)?))),
            (2, Wire::String(message.into())),
        ],
    ))
}

pub(super) struct Requests<'a, 'host, C> {
    pub scope: &'a GoogleLiveSession<'host>,
    pub api: &'a GoogleRpc,
    pub cookies: &'a mut C,
    pub shutdown: watch::Receiver<bool>,
}

impl<C: CookieStore> Requests<'_, '_, C> {
    pub async fn message(
        &mut self,
        address: &DynamicMessage,
    ) -> Result<DynamicMessage, OperationFailure> {
        let mut response = self
            .call(
                "get_message",
                "GetMessageResponse",
                proto::build(
                    "GetMessageRequest",
                    [
                        (1, Wire::Message(address.clone())),
                        (100, Wire::Message(build_header())),
                    ],
                ),
                false,
            )
            .await?;
        let Some(Wire::Message(mut row)) = response.take_field_by_number(1) else {
            return Err(decoding());
        };
        if row.take_field_by_number(1) != Some(Wire::Message(address.clone()))
            || row
                .get_field_by_number(8)
                .as_deref()
                .is_some_and(|date| *date != Wire::I64(0))
            || row.get_field_by_number(28).as_deref() != Some(&Wire::EnumNumber(1))
        {
            return Err(decoding());
        }
        Ok(row)
    }

    pub async fn label(
        &mut self,
        address: DynamicMessage,
        label: Label,
        applied: bool,
    ) -> Result<(), OperationFailure> {
        let (method, request, reply) = if applied {
            (
                "apply_message_label",
                "ApplyMessageLabelRequest",
                "ApplyMessageLabelResponse",
            )
        } else {
            (
                "remove_message_label",
                "RemoveMessageLabelRequest",
                "RemoveMessageLabelResponse",
            )
        };
        let fields = match label {
            Label::Pin => vec![(1, Wire::I32(2)), (3, Wire::I64(0))],
            Label::Star => vec![(1, Wire::I32(1))],
        };
        let label = proto::build("MessageLabel", fields);
        self.call(
            method,
            reply,
            proto::build(
                request,
                [
                    (1, Wire::Message(address)),
                    (2, Wire::Message(label)),
                    (100, Wire::Message(build_header())),
                ],
            ),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn call(
        &mut self,
        method: &'static str,
        response: &str,
        body: DynamicMessage,
        empty: bool,
    ) -> Result<DynamicMessage, OperationFailure> {
        self.call_decoded(
            method,
            response,
            body.encode_to_vec(),
            empty,
            |message, _| message,
        )
        .await
    }

    pub async fn call_bytes(
        &mut self,
        method: &'static str,
        response: &str,
        body: Vec<u8>,
        empty: bool,
    ) -> Result<(DynamicMessage, Vec<u8>), OperationFailure> {
        self.call_decoded(method, response, body, empty, |message, bytes| {
            (message, bytes.into_owned())
        })
        .await
    }

    async fn call_decoded<T>(
        &mut self,
        method: &'static str,
        response: &str,
        body: Vec<u8>,
        empty: bool,
        decode: impl Fn(DynamicMessage, std::borrow::Cow<'_, [u8]>) -> T,
    ) -> Result<T, OperationFailure> {
        let reply = self
            .api
            .call(
                RpcRequest {
                    method,
                    body,
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: MAX_REPLY,
                },
                self.cookies,
                self.shutdown.clone(),
            )
            .await
            .map_err(|_| transport())?;
        match reply.status {
            200 => {}
            401 => return Err(provider_error(json!({"type":"notAuthenticated"}))),
            _ => return Err(transport()),
        }
        if empty && reply.body.is_empty() {
            return proto::decode(response, &[])
                .map(|message| decode(message, std::borrow::Cow::Borrowed(&[])))
                .map_err(|_| decoding());
        }
        reply
            .candidates()
            .find_map(|(_, bytes)| {
                proto::decode(response, bytes.as_ref())
                    .ok()
                    .map(|message| decode(message, bytes))
            })
            .ok_or_else(decoding)
    }
}

pub(super) fn parent(topic: DynamicMessage) -> DynamicMessage {
    proto::build("MessageParentId", [(4, Wire::Message(topic))])
}

pub(super) fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}

pub(super) fn decoding() -> OperationFailure {
    provider_error(
        json!({"type":"decoding","message":"The provider returned invalid message label data."}),
    )
}

fn transport() -> OperationFailure {
    provider_error(
        json!({"type":"transport","message":"The provider message label request failed."}),
    )
}

fn provider_error(details: Value) -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(details),
    }
}

pub(super) fn retain_visible(storage: &Storage<'_>, pins: &mut Value) -> Result<(), Error> {
    let messages = pins["messages"].as_array_mut().ok_or(Error::Codec)?;
    let mut visible = Vec::with_capacity(messages.len());
    for row in messages.drain(..) {
        if message::visible_in_query(storage, Fields::new(&row)?)? {
            visible.push(row);
        }
    }
    *messages = visible;
    let authors: BTreeSet<_> = messages
        .iter()
        .filter_map(|row| row["sender"].as_str())
        .map(identity)
        .collect();
    pins["members"]
        .as_array_mut()
        .ok_or(Error::Codec)?
        .retain(|row| {
            row["id"]
                .as_str()
                .is_some_and(|id| authors.contains(&identity(id)))
        });
    Ok(())
}
