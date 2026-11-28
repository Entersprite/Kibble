//! Per-account ownership and backpressure for durable event subscriptions.
//! The transport owns the actual stream and reports its delivery outcome.

const MAXIMUM_SUBSCRIPTIONS: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Attachment {
    pub first: u64,
    pub second: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Handle {
    pub ticket: u64,
    pub slot: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenPlan {
    pub buffer: usize,
    pub replay_limit: usize,
}

pub enum Delivery {
    Enqueued,
    Dropped,
    Terminated,
    Invalid,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Keep = 0,
    Remove = 1,
    Resynchronize = 2,
    EndInvalid = 3,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Slot {
    ticket: u64,
    attachment: Attachment,
    attached: bool,
}

/// The zeroed C representation is the empty registry. Tickets are monotonic
/// for the lifetime of the account runtime, including across an explicit drain.
#[repr(C)]
pub struct Subscriptions {
    active: u64,
    last_ticket: u64,
    slots: [Slot; MAXIMUM_SUBSCRIPTIONS],
}

impl Default for Subscriptions {
    fn default() -> Self {
        Self {
            active: 0,
            last_ticket: 0,
            slots: [Slot::default(); MAXIMUM_SUBSCRIPTIONS],
        }
    }
}

impl Subscriptions {
    pub fn active(&self) -> u64 {
        self.active
    }

    pub fn open_plan(&self) -> Option<OpenPlan> {
        (self.active != u64::MAX && self.last_ticket < u64::MAX).then_some(OpenPlan {
            buffer: 8,
            replay_limit: crate::journal::MAXIMUM_EVENTS as usize,
        })
    }

    pub fn register(&mut self, attachment: Option<Attachment>) -> Option<Handle> {
        let slot = self.active.trailing_ones() as usize;
        let entry = self.slots.get_mut(slot)?;
        let ticket = self.last_ticket.checked_add(1)?;
        *entry = Slot {
            ticket,
            attachment: attachment.unwrap_or_default(),
            attached: attachment.is_some(),
        };
        self.last_ticket = ticket;
        self.active |= 1u64 << slot;
        Some(Handle {
            ticket,
            slot: slot as u8,
        })
    }

    pub fn occupant(&self, slot: u8) -> Option<Handle> {
        let bit = 1u64.checked_shl(slot.into())?;
        if self.active & bit == 0 {
            return None;
        }
        Some(Handle {
            ticket: self.slots.get(usize::from(slot))?.ticket,
            slot,
        })
    }

    pub fn remove(&mut self, handle: Handle) -> bool {
        if self.occupant(handle.slot) != Some(handle) {
            return false;
        }
        self.active &= !(1u64 << handle.slot);
        true
    }

    pub fn observe(&mut self, handle: Handle, delivery: Delivery) -> Effect {
        let effect = match delivery {
            Delivery::Enqueued => Effect::Keep,
            Delivery::Dropped => Effect::Resynchronize,
            Delivery::Terminated => Effect::Remove,
            Delivery::Invalid => Effect::EndInvalid,
        };
        if effect == Effect::Keep || self.remove(handle) {
            effect
        } else {
            Effect::Keep
        }
    }

    /// Returns the slots retired by this attachment. Unattached subscriptions
    /// and subscriptions belonging to other leases stay registered.
    pub fn close_attachment(&mut self, attachment: Attachment) -> u64 {
        let mut closed = 0u64;
        for (index, entry) in self.slots.iter().enumerate() {
            let bit = 1u64 << index;
            if self.active & bit != 0 && entry.attached && entry.attachment == attachment {
                closed |= bit;
            }
        }
        self.active &= !closed;
        closed
    }

    pub fn drain(&mut self) -> u64 {
        core::mem::take(&mut self.active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_termination_cannot_remove_a_replacement_in_the_same_slot() {
        let mut subscriptions = Subscriptions::default();
        let old = subscriptions.register(None).unwrap();
        assert_eq!(
            subscriptions.observe(old, Delivery::Dropped),
            Effect::Resynchronize
        );
        let replacement = subscriptions.register(None).unwrap();
        assert_eq!(old.slot, replacement.slot);
        assert_ne!(old.ticket, replacement.ticket);
        assert!(!subscriptions.remove(old));
        assert_eq!(subscriptions.occupant(old.slot), Some(replacement));
        assert_eq!(subscriptions.drain(), 1);
        assert_eq!(subscriptions.active(), 0);
        let next = subscriptions.register(None).unwrap();
        assert_ne!(next.ticket, replacement.ticket);
    }

    #[test]
    fn limits_subscribers_and_closes_only_the_retired_attachment() {
        let mut subscriptions = Subscriptions::default();
        let first = Attachment {
            first: 0,
            second: 0,
        };
        let second = Attachment {
            first: 0,
            second: 1,
        };
        assert_eq!(
            subscriptions.open_plan(),
            Some(OpenPlan {
                buffer: 8,
                replay_limit: 256,
            })
        );
        subscriptions.register(None).unwrap();
        subscriptions.register(Some(second)).unwrap();
        for _ in 2..64 {
            subscriptions.register(Some(first)).unwrap();
        }
        assert_eq!(subscriptions.open_plan(), None);
        assert_eq!(subscriptions.register(None), None);
        assert_eq!(subscriptions.close_attachment(first), u64::MAX - 3);
        assert_eq!(subscriptions.active(), 3);
        assert!(subscriptions.open_plan().is_some());
    }

    #[test]
    fn delivery_removes_only_the_affected_live_subscription() {
        let mut subscriptions = Subscriptions::default();
        let first = subscriptions.register(None).unwrap();
        let second = subscriptions.register(None).unwrap();
        assert_eq!(
            subscriptions.observe(first, Delivery::Enqueued),
            Effect::Keep
        );
        assert_eq!(
            subscriptions.observe(second, Delivery::Invalid),
            Effect::EndInvalid
        );
        assert_eq!(subscriptions.active(), 1);
        assert_eq!(
            subscriptions.observe(second, Delivery::Dropped),
            Effect::Keep
        );
        assert_eq!(
            subscriptions.observe(first, Delivery::Terminated),
            Effect::Remove
        );
        assert_eq!(subscriptions.active(), 0);
    }
}
