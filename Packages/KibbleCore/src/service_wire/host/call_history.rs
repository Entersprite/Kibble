use super::{projection, records::equivalent};
use crate::{
    service_wire::OperationFailure,
    storage::{CallBefore, Error, ProjectionQuery, Storage},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};

const MAX_CURSOR_BYTES: usize = 16_384;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Query {
    #[serde(rename = "conversationID")]
    conversation: Option<String>,
    cursor: Option<String>,
    limit: i64,
    #[serde(skip)]
    before: Option<Position>,
}

// Shared with ChatKit's CallHistoryPosition. Keep the exact SQLite Unix time
// for the keyset, independent of the precision of a displayed message date.
#[derive(Deserialize, Serialize)]
struct Position {
    #[serde(rename = "conversationID", skip_serializing_if = "Option::is_none")]
    conversation: Option<String>,
    #[serde(rename = "messageID")]
    message: String,
    time: f64,
}

impl Query {
    pub(super) fn decode(payload: &Value) -> Result<Self, OperationFailure> {
        let mut query: Self =
            serde_json::from_value(payload["query"].clone()).map_err(|_| invalid())?;
        if let Some(cursor) = query.cursor.take() {
            query.before = Some(query.decode_position(&cursor).ok_or_else(invalid)?);
        }
        query.projection().plan().map_err(|_| invalid())?;
        Ok(query)
    }

    fn decode_position(&self, cursor: &str) -> Option<Position> {
        if cursor.len() > MAX_CURSOR_BYTES {
            return None;
        }
        let position: Position = serde_json::from_slice(&STANDARD.decode(cursor).ok()?).ok()?;
        let same_scope = match (
            self.conversation.as_deref(),
            position.conversation.as_deref(),
        ) {
            (Some(expected), Some(actual)) => equivalent(expected, actual),
            (None, None) => true,
            _ => false,
        };
        same_scope.then_some(position)
    }

    fn projection(&self) -> ProjectionQuery<'_> {
        ProjectionQuery::CallHistory {
            conversation: self.conversation.as_deref().map(str::as_bytes),
            before: self.before.as_ref().map(|position| CallBefore {
                time: position.time,
                message: position.message.as_bytes(),
            }),
            limit: self.limit,
        }
    }

    pub(super) fn read(&self, storage: &Storage<'_>) -> Result<Value, Error> {
        let limit = self.limit as usize;
        let mut messages = Vec::with_capacity(limit);
        let mut last_time = None;
        let mut has_more = false;
        storage.read_projection(self.projection(), |row| {
            if messages.len() == limit {
                has_more = true;
            } else {
                let (message, time) = projection::message_with_time(row)?;
                last_time = time;
                messages.push(message);
            }
            Ok(())
        })?;
        let mut page = json!({"messages":messages});
        if has_more {
            let position = Position {
                conversation: self.conversation.clone(),
                message: page["messages"][limit - 1]["id"]
                    .as_str()
                    .ok_or(Error::Codec)?
                    .into(),
                time: last_time.ok_or(Error::Codec)?,
            };
            let bytes = serde_json::to_vec(&position).map_err(|_| Error::Codec)?;
            page["nextCursor"] = json!(STANDARD.encode(bytes));
        }
        Ok(page)
    }
}

fn invalid() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}
