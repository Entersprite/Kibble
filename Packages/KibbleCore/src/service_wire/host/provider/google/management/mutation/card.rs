use super::super::super::{
    cards,
    history::identifier,
    labels::{Requests, address, failure},
    proto,
    recovery::build_header,
    writes::{group_id, topic_id},
};
use super::super::{invalid, scope_retired, wire::decoding};
use super::{ConversationWrite, overloaded};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{
            provider::{commands::storage_failure, query::unchanged_since},
            records::equivalent,
            refusal,
        },
    },
};
use prost_reflect::Value as Wire;
use serde_json::{Value, json};
use std::string::String;

pub(super) struct CardAction {
    pub conversation: String,
    thread: String,
    message: String,
    token: String,
}

impl CardAction {
    pub fn decode(value: &Value) -> Result<Self, OperationFailure> {
        let conversation = identifier(&value["conversation"])?;
        let thread = identifier(&value["thread"])?;
        let message = identifier(&value["message"])?;
        let token = value["action"]["id"]
            .as_str()
            .filter(|token| (1..=cards::actions::MAX_TOKEN).contains(&token.len()))
            .ok_or_else(invalid)?;
        if group_id(conversation).is_none() {
            return Err(invalid());
        }
        Ok(Self {
            conversation: conversation.into(),
            thread: thread.into(),
            message: message.into(),
            token: token.into(),
        })
    }

    fn changed(&self, event: &Value) -> bool {
        let same = |value: &Value| {
            value
                .as_str()
                .is_some_and(|id| equivalent(id, &self.message))
        };
        match event["type"].as_str() {
            Some("messageReceived" | "messageUpdated") => same(&event["message"]["id"]),
            Some("messageDeleted") => same(&event["id"]),
            _ => false,
        }
    }
}

impl ConversationWrite {
    pub(super) async fn invoke_card_action(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        target: &CardAction,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let baseline = self.snapshot(requests.scope, &target.conversation)?;
        if baseline.row.is_none() {
            return Err(refusal(Failure::NotAuthorized));
        }
        let message_id =
            address(&target.conversation, &target.thread, &target.message).ok_or_else(invalid)?;
        let row = requests.message(&message_id).await?;
        let row = proto::fields(row).map_err(|_| decoding())?;
        let (bot, action) = cards::actions::find(&Fields::new(&row), &target.token)
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        let group = group_id(&target.conversation).ok_or_else(invalid)?;
        let topic = topic_id(&target.conversation, &target.thread).ok_or_else(invalid)?;
        let request = proto::build(
            "SubmitFormActionRequest",
            [
                (1, Wire::I32(1)),
                (2, Wire::Message(message_id)),
                (3, Wire::Message(bot)),
                (4, Wire::Message(action)),
                (6, Wire::Message(group)),
                (8, Wire::Message(topic)),
                (9, Wire::Message(build_header())),
            ],
        );
        if !caller_present() {
            return Err(overloaded());
        }
        self.claim(requests.scope, |storage| {
            unchanged_since(storage, &baseline.cursor, |event| {
                scope_retired(event, &target.conversation) || target.changed(event)
            })
        })?;
        let response = requests
            .call(
                "submit_form_action",
                "SubmitFormActionResponse",
                request,
                false,
            )
            .await?;
        if response.unknown_fields().next().is_some() {
            return Err(failure("operationUnknown"));
        }
        let response = proto::fields(response).map_err(|_| decoding())?;
        let response = Fields::new(&response);
        let card = response.nested(3).as_ref().map(cards::display);
        let setup_url = response.text(4).and_then(cards::target);
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        let safe = self
            .binding(&mut host)?
            .database
            .read(|storage| {
                unchanged_since(storage, &baseline.cursor, |event| {
                    scope_retired(event, &target.conversation)
                })
            })
            .map_err(storage_failure)?;
        if !safe {
            return Err(failure("operationUnknown"));
        }
        self.commit_locked(
            &mut host,
            json!({"card":card,"setupURL":setup_url}),
            None,
            false,
        )
    }
}
