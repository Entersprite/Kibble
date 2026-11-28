use crate::link::{Cleanup, INSTALL_STEPS, Phase};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_link_phase(value: *const u8, len: usize) -> u8 {
    if len == 0 {
        return Phase::Unknown as u8;
    }
    // SAFETY: the caller borrows a live UTF-8 buffer for this call.
    Phase::from_wire(unsafe { core::slice::from_raw_parts(value, len) }) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_is_terminal(phase: u8) -> bool {
    Phase::from_code(phase).is_terminal()
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_capture(phase: u8, expired: bool) -> bool {
    Phase::from_code(phase).permits_capture(expired)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_restore(phase: u8, expired: bool) -> u8 {
    Phase::from_code(phase).restore(expired) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_advance(phase: u8, cancel: bool, expired: bool) -> u8 {
    Phase::from_code(phase).advance(cancel, expired) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_cleanup_step(action: u8, has_previous: bool, index: u8) -> u8 {
    let cleanup = match action {
        0 => Cleanup::Cancel,
        1 => Cleanup::Commit { has_previous },
        2 => Cleanup::Duplicate,
        _ => return 0,
    };
    cleanup
        .steps()
        .get(usize::from(index))
        .map_or(0, |step| *step as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_link_install_step(index: u8) -> u8 {
    INSTALL_STEPS
        .get(usize::from(index))
        .map_or(0, |step| *step as u8)
}
