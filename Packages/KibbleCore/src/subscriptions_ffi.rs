use crate::subscriptions::{Attachment, Delivery, Effect, Handle, Subscriptions};

#[repr(C)]
#[derive(Default)]
pub struct Plan {
    buffer: usize,
    replay_limit: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_plan(state: &Subscriptions) -> Plan {
    state.open_plan().map_or_else(Plan::default, |plan| Plan {
        buffer: plan.buffer,
        replay_limit: plan.replay_limit,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_register(
    state: &mut Subscriptions,
    attached: bool,
    attachment: Attachment,
) -> Handle {
    state
        .register(attached.then_some(attachment))
        .unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_remove(state: &mut Subscriptions, handle: Handle) -> bool {
    state.remove(handle)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_delivery(
    state: &mut Subscriptions,
    slot: u8,
    result: u8,
) -> u8 {
    let Some(handle) = state.occupant(slot) else {
        return Effect::Keep as u8;
    };
    let delivery = match result {
        0 => Delivery::Enqueued,
        1 => Delivery::Dropped,
        2 => Delivery::Terminated,
        _ => Delivery::Invalid,
    };
    state.observe(handle, delivery) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_close_attachment(
    state: &mut Subscriptions,
    attachment: Attachment,
) -> u64 {
    state.close_attachment(attachment)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_subscriptions_drain(state: &mut Subscriptions) -> u64 {
    state.drain()
}
