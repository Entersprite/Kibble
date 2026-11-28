use super::super::{
    labels::{Requests, decoding, failure, parent},
    message_address, message_event,
    profiles::embedded_user,
    proto,
    recovery::build_header,
};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service_wire::{
        OperationFailure,
        host::records::{equivalent, identity},
    },
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};

const PIN_LABEL: i32 = 2;
const PIN_PERMISSION: i64 = 59;
const PAGE_SIZE: i32 = 100;

impl<C: CookieStore> Requests<'_, '_, C> {
    pub async fn permission(
        &mut self,
        conversation: &str,
        self_id: &str,
        group: &DynamicMessage,
    ) -> Result<bool, OperationFailure> {
        let details = self.group_details(group, conversation).await?;
        if details.is_none_or(|details| details.state != 2) {
            return Err(failure("notAuthorized"));
        }
        Ok(self
            .scoped_permissions(group, self_id)
            .await?
            .grants(PIN_PERMISSION))
    }

    pub async fn list(
        &mut self,
        conversation: &str,
        group: &DynamicMessage,
        can_modify: bool,
    ) -> Result<Value, OperationFailure> {
        let topic = proto::build(
            "TopicId",
            [
                (2, Wire::String("".into())),
                (3, Wire::Message(group.clone())),
            ],
        );
        let label = proto::build("MessageLabel", [(1, Wire::I32(PIN_LABEL))]);
        let filter = proto::build(
            "MessageFilter",
            [
                (8, Wire::List(vec![Wire::Message(label)])),
                (9, Wire::I64(-1)),
            ],
        );
        let response = self
            .call(
                "list_messages",
                "ListMessagesResponse",
                proto::build(
                    "ListMessagesRequest",
                    [
                        (1, Wire::Message(parent(topic))),
                        (2, Wire::I32(PAGE_SIZE)),
                        (4, Wire::Message(filter)),
                        (100, Wire::Message(build_header())),
                    ],
                ),
                true,
            )
            .await?;
        let typed = proto::fields(response).map_err(|_| decoding())?;
        let rows = Fields::new(&typed).repeated(1);
        if rows.len() > PAGE_SIZE as usize {
            return Err(decoding());
        }
        let mut ids = BTreeSet::new();
        let mut messages = Vec::new();
        let mut members = BTreeMap::new();
        for row in rows {
            let (id, scope, _) = row
                .nested(1)
                .and_then(|address| message_address(&address))
                .ok_or_else(decoding)?;
            if !equivalent(&scope, conversation)
                || !ids.insert(identity(id))
                || row.integer(8).unwrap_or_default() != 0
            {
                return Err(decoding());
            }
            if let Some(member) = row.nested(2).and_then(|user| embedded_user(&user)) {
                let id = member["id"].as_str().ok_or_else(decoding)?;
                members.entry(identity(id)).or_insert(member);
            }
            let message = message_event(row, false)
                .ok()
                .flatten()
                .ok_or_else(decoding)?;
            messages.push(message["message"].clone());
        }
        Ok(
            json!({"messages":messages,"members":members.into_values().collect::<Vec<_>>(),"canModify":can_modify}),
        )
    }
}
