use super::conversation_id;
use crate::pblite::Fields;
use serde_json::{Value, json};
use std::string::String;

pub(super) struct Address {
    pub(super) conversation: String,
    pub(super) thread: Option<String>,
}

impl Address {
    pub(super) fn value(&self) -> Value {
        let mut address = json!({"conversation":self.conversation});
        if let Some(thread) = &self.thread {
            address["thread"] = json!(thread);
        }
        address
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn matches(&self, value: &Value) -> bool {
        use crate::service_wire::host::records::equivalent;
        value["conversation"]
            .as_str()
            .is_some_and(|id| equivalent(id, &self.conversation))
            && match &self.thread {
                Some(thread) => value["thread"]
                    .as_str()
                    .is_some_and(|id| equivalent(id, thread)),
                None => value["thread"].is_null(),
            }
    }
}

pub(super) fn identifier(id: &str) -> bool {
    (1..=4096).contains(&id.len())
}

pub(super) fn record_id<'p>(id: &Fields<'p, '_>) -> Option<(&'p str, Address)> {
    let record = id.text(1).filter(|id| identifier(id))?;
    let conversation = conversation_id(&id.nested(2)?).filter(|id| identifier(id))?;
    let thread = if id.values(3).next().is_some() {
        Some(id.text(3).filter(|id| identifier(id))?.into())
    } else {
        None
    };
    Some((
        record,
        Address {
            conversation,
            thread,
        },
    ))
}

pub(super) fn change_event(payload: Option<Fields<'_, '_>>, tag: i64) -> Value {
    let record = payload.and_then(|row| row.nested(1));
    let address = record
        .as_ref()
        .and_then(|row| row.nested(1))
        .and_then(|id| record_id(&id))
        .map(|(_, address)| address.value());
    let (drafts, scheduled) = match record.and_then(|row| row.integer(7)) {
        Some(1) => (tag == 89, true),
        Some(2) => (true, false),
        _ => (true, true),
    };
    let mut event = json!({
        "type":"unsentMessagesChanged",
        "change":{"drafts":drafts,"scheduled":scheduled}
    });
    if let Some(address) = address {
        event["change"]["address"] = address;
    }
    event
}
#[cfg(feature = "service-runtime")]
pub(super) mod wire;
