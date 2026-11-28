//! The Swift platform adapter borrows the provider's active and saved host policy.

use crate::{
    meet_data::{Error, host_policy as policy, utf8},
    meet_data_ffi::{Append, Slice, code},
};
use core::ffi::c_void;

fn tri_state(value: Option<bool>) -> u8 {
    value.map_or(0, |value| 1 + u8::from(value))
}

fn boolean(value: u8) -> Option<bool> {
    match value {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

#[repr(C)]
pub struct SpacePolicy {
    continuous_chat: Slice,
    management: u8,
    reactions_locked: u8,
    chat: u8,
    chat_with_default: u8,
    screen: u8,
    microphone: u8,
    camera: u8,
    waiting_room: u8,
    joining_before_host: u8,
    join_requests: u8,
    preset: u8,
    presets: u8,
    saved_chat: u8,
    saved_chat_with_default: u8,
    saved_screen: u8,
    saved_joining_before_host: u8,
    saved_join_requests: u8,
    saved_preset: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_host_observe(input: Slice) -> SpacePolicy {
    // SAFETY: the caller lends the provider bytes through the synchronous copy.
    let policy = (unsafe { input.view() })
        .map(policy::observe)
        .unwrap_or_default();
    SpacePolicy {
        continuous_chat: policy
            .continuous_chat
            .map_or_else(Slice::missing, Slice::text),
        management: tri_state(policy.management),
        reactions_locked: tri_state(policy.reactions_locked),
        chat: tri_state(policy.chat),
        chat_with_default: tri_state(policy.chat_with_default),
        screen: tri_state(policy.screen),
        microphone: tri_state(policy.microphone),
        camera: tri_state(policy.camera),
        waiting_room: tri_state(policy.waiting_room),
        joining_before_host: tri_state(policy.joining_before_host),
        join_requests: tri_state(policy.join_requests),
        preset: policy.preset.map_or(0, |preset| preset as u8),
        presets: policy.presets,
        saved_chat: tri_state(policy.saved_chat),
        saved_chat_with_default: tri_state(policy.saved_chat_with_default),
        saved_screen: tri_state(policy.saved_screen),
        saved_joining_before_host: tri_state(policy.saved_joining_before_host),
        saved_join_requests: tri_state(policy.saved_join_requests),
        saved_preset: policy.saved_preset.map_or(0, |preset| preset as u8),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_host_write(
    space: Slice,
    request: Slice,
    setting: u8,
    preset: u8,
    enabled: bool,
    output: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: both input slices are borrowed throughout this synchronous call.
    let (Some(space), Some(request), Some(append)) = (
        (unsafe { space.view() }).and_then(utf8),
        (unsafe { request.view() }).and_then(utf8),
        append,
    ) else {
        return code(Err(Error::InvalidIdentifier));
    };
    let change = if let Some(setting) = policy::Setting::from_value(setting) {
        policy::Change::Setting(setting, enabled)
    } else if let Some(preset) = policy::Preset::from_value(u64::from(preset)) {
        policy::Change::Access(preset)
    } else {
        return code(Err(Error::InvalidIdentifier));
    };
    code(policy::write_change(space, change, request, |bytes| {
        // SAFETY: each borrowed segment remains live during the callback.
        unsafe { append(output, bytes.as_ptr(), bytes.len()) };
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_grant(
    existing: bool,
    version: u64,
    observed: u64,
    enabled: bool,
) -> bool {
    policy::accepts_grant(existing.then_some(version), observed, enabled)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_role(
    existing: bool,
    version: u64,
    prior: u64,
    observed: u64,
    role: u64,
) -> bool {
    policy::accepts_role(existing.then_some((version, prior)), observed, role)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_permissions(
    role: u64,
    chat: u8,
    legacy_lock: bool,
    microphone: u8,
    camera: u8,
    screen: u8,
) -> policy::Permissions {
    policy::permissions(
        role,
        boolean(chat),
        legacy_lock,
        boolean(microphone),
        boolean(camera),
        boolean(screen),
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_admission(role: u64, available: bool, management: bool) -> u8 {
    policy::admission(role, available, management)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_can_admit(scope: u8, state: u64) -> bool {
    policy::can_admit(scope, state)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_route(
    existing: bool,
    version: u64,
    observed: u64,
    same: bool,
) -> u8 {
    policy::route(existing.then_some(version), observed, same) as u8
}

type VisitAction = unsafe extern "C" fn(*mut c_void, Slice);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_host_before_snapshot(
    output: *mut c_void,
    visit: Option<VisitAction>,
) {
    if let Some(visit) = visit {
        policy::before_snapshot(|name| {
            // SAFETY: the static action name remains live during the callback.
            unsafe { visit(output, Slice::text(name)) };
        });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_host_action_mask(name: Slice) -> u64 {
    // SAFETY: the action name is borrowed for this lookup.
    (unsafe { name.view() })
        .and_then(utf8)
        .map_or(0, policy::action_mask)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_host_actions(
    input: policy::ActionPolicy,
    output: *mut c_void,
    visit: Option<VisitAction>,
) -> bool {
    if let Some(visit) = visit {
        policy::visit_actions(&input, |name| {
            // SAFETY: the static action name remains live during the callback.
            unsafe { visit(output, Slice::text(name)) };
        });
    }
    input.publishes_settings()
}

#[repr(C)]
pub struct Confirmation {
    pub displayed: u8,
    pub active_chat: u8,
    pub saved_chat: u8,
    pub saved_screen: u8,
    pub saved_joining: u8,
    pub saved_requests: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_host_confirms(
    setting: u8,
    enabled: bool,
    state: Confirmation,
) -> bool {
    let state = policy::SettingReadback {
        displayed: boolean(state.displayed),
        active_chat: boolean(state.active_chat),
        saved_chat: boolean(state.saved_chat),
        saved_screen: boolean(state.saved_screen),
        saved_joining: boolean(state.saved_joining),
        saved_requests: boolean(state.saved_requests),
    };
    policy::Setting::from_value(setting)
        .is_some_and(|setting| policy::confirms_setting(setting, enabled, state))
}
