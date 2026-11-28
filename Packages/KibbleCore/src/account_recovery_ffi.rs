use crate::account_recovery::{
    Cleanup, IncidentFacts, authentication_action, can_erase_authentication, restore,
    runtime_incident,
};

use crate::service_ffi::authentication;

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_restore(state: u8, enabled: bool, removing: bool) -> u8 {
    restore(authentication(state), enabled, removing) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_authentication_action(
    state: u8,
    sign_out: bool,
    removing: bool,
    busy: bool,
) -> u8 {
    authentication_action(authentication(state), sign_out, removing, busy) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_can_erase_authentication(
    state: u8,
    removing: bool,
    changing: bool,
    generation_matches: bool,
) -> bool {
    can_erase_authentication(
        authentication(state),
        removing,
        changing,
        generation_matches,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_runtime_incident(facts: IncidentFacts) -> u8 {
    runtime_incident(facts) as u8
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_account_cleanup_step(
    removing: bool,
    forget_settings: bool,
    index: u8,
) -> u8 {
    let plan = if removing {
        Cleanup::Removal { forget_settings }
    } else {
        Cleanup::Authentication
    };
    plan.steps()
        .get(usize::from(index))
        .map_or(0, |step| *step as u8)
}
