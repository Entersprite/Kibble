//! Complete account snapshots and the lifecycle of their watches.

use crate::service::MAXIMUM_FRAME_BYTES;

const ACCOUNTS: &[u8] = br#"{"accounts":"#;
const PENDING_LINKS: &[u8] = br#","pendingLinks":"#;
const END: &[u8] = b"}";

#[repr(C)]
pub struct WatchRegistry {
    limit: usize,
    last_ticket: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plan {
    pub slot: usize,
    pub buffer: usize,
}

impl WatchRegistry {
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            last_ticket: 0,
        }
    }

    /// The host grows its backing slots only when the plan selects a new one.
    pub fn plan(&self, slots: &[u64]) -> Option<Plan> {
        let slot = slots
            .iter()
            .position(|&ticket| ticket == 0)
            .unwrap_or(slots.len());
        (slot < self.limit && self.last_ticket != u64::MAX).then_some(Plan { slot, buffer: 1 })
    }

    /// Register after the first complete snapshot is available, within the
    /// same service turn as planning.
    pub fn register(&mut self, index: usize, slot: &mut u64) -> Option<u64> {
        if index >= self.limit || *slot != 0 {
            return None;
        }
        let ticket = self.last_ticket.checked_add(1)?;
        self.last_ticket = ticket;
        *slot = ticket;
        Some(ticket)
    }
}

pub fn remove(slot: &mut u64, ticket: u64) -> bool {
    if ticket == 0 || *slot != ticket {
        return false;
    }
    *slot = 0;
    true
}

pub const fn account_visible(same_principal: bool, account_granted: bool) -> bool {
    same_principal && account_granted
}

pub const fn link_visible(
    can_link: bool,
    same_principal: bool,
    same_device: bool,
    target_granted: bool,
    terminal: bool,
) -> bool {
    can_link && same_principal && same_device && target_granted && !terminal
}

pub const fn ready(
    enabled: bool,
    removing: bool,
    authentication_required: bool,
    current_instance: bool,
    current_revision: bool,
) -> bool {
    enabled && !removing && !authentication_required && current_instance && current_revision
}

/// The typed domain codec supplies the two encoded arrays. Check the whole
/// frame size before emitting any bytes to the transport.
pub fn write_snapshot(
    accounts: &[u8],
    pending_links: &[u8],
    mut append: impl FnMut(&[u8]),
) -> bool {
    let size = (ACCOUNTS.len() + PENDING_LINKS.len() + END.len())
        .saturating_add(accounts.len())
        .saturating_add(pending_links.len());
    if size > MAXIMUM_FRAME_BYTES {
        return false;
    }
    for part in [ACCOUNTS, accounts, PENDING_LINKS, pending_links, END] {
        append(part);
    }
    true
}

#[cfg(test)]
mod tests {
    extern crate std;
    use self::std::{vec, vec::Vec};
    use super::*;

    #[test]
    fn allocation_is_lazy_and_cancellation_is_ticket_scoped() {
        let mut state = WatchRegistry::new(2);
        let mut slots = Vec::new();
        for index in 0..2 {
            assert_eq!(
                state.plan(&slots),
                Some(Plan {
                    slot: index,
                    buffer: 1
                })
            );
            slots.push(0);
            assert!(state.register(index, &mut slots[index]).is_some());
        }
        assert_eq!(state.plan(&slots), None);
        assert_eq!(WatchRegistry::new(0).plan(&[]), None);
        let old = slots[0];
        assert!(remove(&mut slots[0], old));
        let replacement = state.register(0, &mut slots[0]).unwrap();
        assert!(!remove(&mut slots[0], old));
        assert_eq!(slots[0], replacement);
        assert_eq!(slots[1], 2);
    }

    #[test]
    fn grants_device_and_current_runtime_are_checked_independently() {
        assert!(account_visible(true, true));
        assert!(!account_visible(false, true));
        assert!(!account_visible(true, false));
        assert!(link_visible(true, true, true, true, false));
        for facts in [
            (false, true, true, true, false),
            (true, false, true, true, false),
            (true, true, false, true, false),
            (true, true, true, false, false),
            (true, true, true, true, true),
        ] {
            assert!(!link_visible(facts.0, facts.1, facts.2, facts.3, facts.4));
        }
        assert!(ready(true, false, false, true, true));
        assert!(!ready(true, false, false, false, true));
        assert!(!ready(true, false, false, true, false));
    }

    #[test]
    fn snapshot_is_byte_exact_and_oversize_emits_nothing() {
        let mut frame = Vec::new();
        assert!(write_snapshot(b"[]", b"[]", |part| frame.extend_from_slice(part)));
        assert_eq!(frame, br#"{"accounts":[],"pendingLinks":[]}"#);
        let mut accounts = vec![b' '; MAXIMUM_FRAME_BYTES - frame.len() + 2];
        accounts[0] = b'[';
        *accounts.last_mut().unwrap() = b']';
        let mut size = 0;
        assert!(write_snapshot(&accounts, b"[]", |part| size += part.len()));
        assert_eq!(size, MAXIMUM_FRAME_BYTES);
        accounts.push(b' ');
        assert!(!write_snapshot(&accounts, b"[]", |_| panic!(
            "partial frame"
        )));
    }
}
