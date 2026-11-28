use super::message_address;
use crate::{pblite::Fields, service_wire::host::records::equivalent};
use serde_json::Value;
use std::{collections::VecDeque, string::String, sync::Arc};

#[cfg(feature = "provider-http")]
const MAXIMUM_ENTRIES: usize = 64;

#[derive(Clone)]
pub(super) struct OwnForward {
    pub destination: String,
    pub thread: Option<String>,
    pub local_id: String,
    pub snapshot: Arc<Value>,
}

#[derive(Default)]
pub(in crate::service_wire::host) struct OwnForwards {
    entries: VecDeque<(OwnForward, usize)>,
}

impl OwnForwards {
    #[cfg(feature = "provider-http")]
    pub(super) fn remember(&mut self, forward: OwnForward) {
        if forward.local_id.is_empty() {
            return;
        }
        let Ok(snapshot) = serde_json::to_vec(forward.snapshot.as_ref()) else {
            return;
        };
        let bytes = snapshot
            .len()
            .saturating_add(forward.local_id.len())
            .saturating_add(forward.destination.len())
            .saturating_add(forward.thread.as_deref().map_or(0, str::len));
        if bytes > crate::service::MAXIMUM_FRAME_BYTES {
            return;
        }
        self.entries.retain(|(old, _)| {
            !(equivalent(&old.local_id, &forward.local_id)
                && equivalent(&old.destination, &forward.destination)
                && old.thread == forward.thread)
        });
        self.entries.push_back((forward, bytes));
        while self.entries.len() > MAXIMUM_ENTRIES
            || self.byte_count() > crate::service::MAXIMUM_FRAME_BYTES
        {
            self.entries.pop_front();
        }
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn forget(&mut self, forward: &OwnForward) {
        self.entries
            .retain(|(old, _)| !Arc::ptr_eq(&old.snapshot, &forward.snapshot));
    }

    #[cfg(feature = "provider-http")]
    fn byte_count(&self) -> usize {
        self.entries.iter().map(|(_, bytes)| *bytes).sum()
    }
}

#[derive(Clone, Copy)]
pub(super) struct OwnEchoes<'a> {
    pub member: &'a str,
    pub forwards: &'a OwnForwards,
}

impl<'a> OwnEchoes<'a> {
    pub fn snapshot(self, message: &Fields<'_, '_>) -> Option<&'a Value> {
        if self.forwards.entries.is_empty()
            || self.member.is_empty()
            || message.integer(8).unwrap_or(0) != 0
            || message.integer(28) == Some(2)
        {
            return None;
        }
        let sender = message.nested(2)?.nested(1)?.text(1)?;
        if !equivalent(sender, self.member) {
            return None;
        }
        let local = message.text(14)?;
        let (_, conversation, thread) = message_address(&message.nested(1)?)?;
        let (entry, _) = self.forwards.entries.iter().rev().find(|(entry, _)| {
            equivalent(local, &entry.local_id)
                && equivalent(&conversation, &entry.destination)
                && entry
                    .thread
                    .as_deref()
                    .is_none_or(|target| equivalent(target, thread))
        })?;
        if let Some(reference) = message.nested(37) {
            let (id, conversation, thread) = message_address(&reference.nested(1)?)?;
            let source = &entry.snapshot["source"];
            if !source["id"]
                .as_str()
                .is_some_and(|found| equivalent(found, id))
                || !source["conversation"]
                    .as_str()
                    .is_some_and(|found| equivalent(found, &conversation))
                || !source["thread"]
                    .as_str()
                    .is_some_and(|found| equivalent(found, thread))
            {
                return None;
            }
        }
        Some(entry.snapshot.as_ref())
    }
}
