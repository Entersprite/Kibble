use crate::{
    service_wire::{
        EventCursor,
        host::{journal, projection, provider::query::unchanged_since, records::equivalent},
    },
    storage::{Error, Storage},
};
use serde_json::Value;

pub(super) struct Fence {
    checkpoint: EventCursor,
    conversation: Value,
}

impl Fence {
    pub fn capture(
        storage: &Storage<'_>,
        account: &str,
        conversation: &str,
    ) -> Result<Self, Error> {
        let row = projection::conversations(storage)?
            .into_iter()
            .find(|row| same(&row["id"], conversation))
            .ok_or(Error::Invalid)?;
        Ok(Self {
            checkpoint: journal::checkpoint(storage, account)?,
            conversation: row,
        })
    }

    pub fn permits(
        &self,
        storage: &Storage<'_>,
        conversation: &str,
        pins: &Value,
    ) -> Result<bool, Error> {
        unchanged_since(storage, &self.checkpoint, |event| {
            self.intersects(event, conversation, pins)
        })
    }

    fn intersects(&self, event: &Value, conversation: &str, pins: &Value) -> bool {
        let scope = |value: &Value| same(value, conversation);
        let member = |value: &Value| {
            value
                .as_str()
                .is_some_and(|id| contains(&pins["members"], id))
        };
        match event["type"].as_str() {
            Some("gap") => true,
            Some("historyInvalidated") => event["conversationIDs"]
                .as_array()
                .is_none_or(|rows| rows.iter().any(scope)),
            Some("conversationRemoved" | "messageDeleted" | "messagePinsChanged") => {
                scope(&event["conversationID"])
            }
            Some("conversationUpdated" | "conversationClassified") => {
                scope(&event["conversation"]["id"])
            }
            Some("conversationsChanged") => event["conversations"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| scope(&row["id"])))
                .is_none_or(|row| {
                    row["members"] != self.conversation["members"]
                        || row["kind"] != self.conversation["kind"]
                }),
            Some("messageUpdated") => scope(&event["message"]["conversationID"]),
            Some("messageReceived") => {
                scope(&event["message"]["conversationID"])
                    && event["message"]["activity"] == "pinnedMessage"
            }
            Some("reactionChanged") => event["messageID"]
                .as_str()
                .is_some_and(|id| contains(&pins["messages"], id)),
            Some("selfIdentified") => member(&event["member"]["id"]),
            Some("membersChanged" | "membersResolved") => {
                scope(&event["conversationID"])
                    || event["members"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| member(&row["id"])))
            }
            _ => false,
        }
    }
}

fn contains(rows: &Value, id: &str) -> bool {
    rows.as_array()
        .is_some_and(|rows| rows.iter().any(|row| same(&row["id"], id)))
}

fn same(value: &Value, id: &str) -> bool {
    value.as_str().is_some_and(|value| equivalent(value, id))
}
