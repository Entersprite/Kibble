use crate::client_interests::{self, PreviousHint, Slot};

#[repr(C)]
pub struct Timing {
    lease_seconds: u32,
    fence_seconds: u32,
    typing_seconds: u32,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_client_interest_timing() -> Timing {
    Timing {
        lease_seconds: client_interests::LEASE_SECONDS,
        fence_seconds: client_interests::FENCE_SECONDS,
        typing_seconds: client_interests::TYPING_SECONDS,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_client_interest_next_revision(revision: u64) -> u64 {
    client_interests::next_revision(revision).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_client_interest_stamp(
    bytes: *const u8,
    count: usize,
    deadline_remaining: f64,
) -> u64 {
    if bytes.is_null() || count == 0 || count > isize::MAX as usize {
        return 0;
    }
    // SAFETY: the caller supplies an immutable buffer for this call.
    let bytes = unsafe { core::slice::from_raw_parts(bytes, count) };
    client_interests::stamp(bytes, deadline_remaining).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_client_interest_attach(
    generation: u64,
    previous: u64,
    has_previous: bool,
    has_lease: bool,
    retained: usize,
    leased: usize,
) -> u8 {
    let slot = has_previous.then_some(Slot {
        generation: previous,
        has_lease,
    });
    client_interests::attach(generation, slot, retained, leased) as u8
}

#[repr(C)]
pub struct Expiry {
    retire_lease: bool,
    forget_session: bool,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_client_interest_expiry(
    has_lease: bool,
    lease_elapsed: bool,
    fence_elapsed: bool,
) -> Expiry {
    let expiry = client_interests::expiry(has_lease, lease_elapsed, fence_elapsed);
    Expiry {
        retire_lease: expiry.retire_lease,
        forget_session: expiry.forget_session,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_client_interest_hint(
    sequence: u64,
    previous: u64,
    has_previous: bool,
    same_command: bool,
    scopes: usize,
) -> u8 {
    let previous = has_previous.then_some(PreviousHint {
        sequence: previous,
        same_command,
    });
    client_interests::hint(sequence, previous, scopes) as u8
}
