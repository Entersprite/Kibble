use crate::operation::State;
use crate::service::{self, AccountAccess, AccountState, Authentication, Failure};

#[repr(C)]
pub struct AccountFacts {
    has_account: bool,
    authorized: bool,
    revision_matches: bool,
    removing: bool,
    enabled: bool,
    changing: bool,
    running: bool,
    authentication: u8,
}

impl AccountFacts {
    fn access(self) -> AccountAccess {
        if !self.has_account {
            return AccountAccess::Missing;
        }
        if !self.authorized {
            return AccountAccess::Unauthorized;
        }
        AccountAccess::Authorized(AccountState {
            revision_matches: self.revision_matches,
            removing: self.removing,
            enabled: self.enabled,
            changing: self.changing,
            running: self.running,
            authentication: authentication(self.authentication),
        })
    }
}

pub(crate) fn authentication(state: u8) -> Authentication {
    match state {
        0 => Authentication::Available,
        1 => Authentication::Erasing,
        2 => Authentication::Required,
        _ => Authentication::Unknown,
    }
}

#[repr(C)]
pub struct Admission {
    route: u32,
    failure: u32,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_service_check_version(current: u64, peer: u64) -> u32 {
    status(service::check_version(current, peer))
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_service_check_availability(ready: bool, expired: bool) -> u32 {
    status(service::check_availability(ready, expired))
}

/// The caller borrows `len` initialized bytes in `operation` for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_service_route_control(
    operation: *const u8,
    len: usize,
    facts: AccountFacts,
) -> Admission {
    let operation = if len == 0 {
        &[]
    } else {
        // SAFETY: the operation buffer is valid for the duration of this call.
        unsafe { core::slice::from_raw_parts(operation, len) }
    };
    match service::route_control(operation, facts.access()) {
        Ok(route) => Admission {
            route: route as u32,
            failure: 0,
        },
        Err(failure) => Admission {
            route: 0,
            failure: failure as u32,
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_service_operation_state(state: *const u8, len: usize) -> u32 {
    if len == 0 || state.is_null() || len > isize::MAX as usize {
        return State::Unknown as u32;
    }
    // SAFETY: the state buffer is borrowed for this synchronous call.
    State::from_wire(unsafe { core::slice::from_raw_parts(state, len) }) as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_service_admit_stream(ready: bool, facts: AccountFacts) -> u32 {
    status(service::admit_stream(ready, facts.access()))
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_service_admit_binary(facts: AccountFacts) -> u32 {
    status(service::admit_binary(facts.access()))
}

fn status(result: Result<(), Failure>) -> u32 {
    result.err().map_or(0, |failure| failure as u32)
}
