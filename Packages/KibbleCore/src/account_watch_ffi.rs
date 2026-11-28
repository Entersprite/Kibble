use crate::account_watch::{self, WatchRegistry};
use crate::service_bytes_ffi::{Append, Bytes};
use core::{ffi::c_void, mem::size_of};

#[repr(C)]
#[derive(Default)]
pub struct Plan {
    slot: usize,
    buffer: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_new(limit: usize) -> WatchRegistry {
    WatchRegistry::new(limit)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_account_watch_plan(
    watch: &WatchRegistry,
    slots: *const u64,
    count: usize,
) -> Plan {
    let slots = if count == 0 {
        &[]
    } else {
        if slots.is_null() || count > isize::MAX as usize / size_of::<u64>() {
            return Plan::default();
        }
        // SAFETY: the host holds the initialized slot array for this call.
        unsafe { core::slice::from_raw_parts(slots, count) }
    };
    watch.plan(slots).map_or_else(Plan::default, |plan| Plan {
        slot: plan.slot,
        buffer: plan.buffer,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_register(
    watch: &mut WatchRegistry,
    index: usize,
    slot: &mut u64,
) -> u64 {
    watch.register(index, slot).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_remove(slot: &mut u64, ticket: u64) -> bool {
    account_watch::remove(slot, ticket)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_visible(
    same_principal: bool,
    account_granted: bool,
) -> bool {
    account_watch::account_visible(same_principal, account_granted)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_link_visible(
    can_link: bool,
    same_principal: bool,
    same_device: bool,
    target_granted: bool,
    terminal: bool,
) -> bool {
    account_watch::link_visible(
        can_link,
        same_principal,
        same_device,
        target_granted,
        terminal,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_watch_ready(
    enabled: bool,
    removing: bool,
    authentication_required: bool,
    current_instance: bool,
    current_revision: bool,
) -> bool {
    account_watch::ready(
        enabled,
        removing,
        authentication_required,
        current_instance,
        current_revision,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_account_watch_snapshot(
    accounts: Bytes,
    pending_links: Bytes,
    context: *mut c_void,
    append: Option<Append>,
) -> bool {
    // SAFETY: input bytes remain borrowable throughout the synchronous call.
    let (Some(accounts), Some(pending_links), Some(append)) = (
        unsafe { accounts.borrow() },
        unsafe { pending_links.borrow() },
        append,
    ) else {
        return false;
    };
    account_watch::write_snapshot(accounts, pending_links, |part| {
        // SAFETY: caller copies each borrowed part before returning.
        unsafe {
            append(context, part.as_ptr(), part.len());
        }
    })
}
