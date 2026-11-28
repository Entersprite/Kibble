use crate::work::{Limits, Usage, Waiter};
use core::ffi::c_void;

#[repr(C)]
pub struct WaiterFacts {
    owner: Usage,
    bypasses: usize,
    interactive: bool,
    present: bool,
}

#[repr(C)]
#[derive(Default)]
pub struct Selection {
    index: usize,
    bypassed: usize,
    found: bool,
    interactive: bool,
    did_bypass: bool,
}

type ReadWaiter = unsafe extern "C" fn(*mut c_void, usize) -> WaiterFacts;

#[unsafe(no_mangle)]
pub extern "C" fn kibble_work_limits(
    total: usize,
    per_owner: usize,
    reserve: usize,
    maximum_bypasses: usize,
) -> Limits {
    Limits::new(total, per_owner, reserve, maximum_bypasses)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_work_admits(
    limits: Limits,
    overall: Usage,
    owner: Usage,
    interactive: bool,
) -> bool {
    limits.admits(overall, owner, interactive)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_work_select(
    limits: Limits,
    overall: Usage,
    count: usize,
    context: *mut c_void,
    read: Option<ReadWaiter>,
) -> Selection {
    let Some(read) = read else {
        return Selection::default();
    };
    let entries = (0..count).map(|index| {
        // SAFETY: the actor keeps the queue view live for this synchronous call.
        let entry = unsafe { read(context, index) };
        entry.present.then_some(Waiter {
            owner: entry.owner,
            interactive: entry.interactive,
            bypasses: entry.bypasses,
        })
    });
    limits
        .next(overall, entries)
        .map_or_else(Selection::default, |next| Selection {
            index: next.index,
            bypassed: next.bypassed.unwrap_or_default(),
            found: true,
            interactive: next.interactive,
            did_bypass: next.bypassed.is_some(),
        })
}
