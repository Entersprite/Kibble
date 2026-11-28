use super::{
    Bytes, FAILED, INVALID, KibbleHost, OK, Output, PROVIDER_CONFLICT, PROVIDER_INACTIVE, deliver,
    failure,
};
use crate::{
    service_wire::host::{NotificationTarget, NotificationVisibility},
    storage::Error,
};
use core::ffi::c_void;
use serde::Deserialize;
use std::string::String;

type Callback = extern "C" fn(*mut c_void);

#[repr(C)]
pub(super) struct Callbacks {
    user: *mut c_void,
    wake: Option<Callback>,
    release: Option<Callback>,
}

pub(super) struct Wake {
    user: *mut c_void,
    wake: Callback,
    release: Callback,
}

// The embedding platform retains this context for the executor and permits
// callbacks on that thread. The callback may only signal the platform worker.
unsafe impl Send for Wake {}

impl Wake {
    pub(super) fn retain(callbacks: Callbacks) -> Option<Self> {
        let release = callbacks.release?;
        let Some(wake) = callbacks.wake else {
            release(callbacks.user);
            return None;
        };
        Some(Self {
            user: callbacks.user,
            wake,
            release,
        })
    }

    pub(super) fn signal(&self) {
        (self.wake)(self.user);
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        (self.release)(self.user);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_register_notifications(
    host: *mut KibbleHost,
    device: Bytes,
    callbacks: Callbacks,
) -> i32 {
    let Some(port) = Wake::retain(callbacks) else {
        return INVALID;
    };
    // SAFETY: the caller keeps the host and input bytes live for this call.
    let (Some(host), Ok(device)) = (unsafe { host.as_ref() }, unsafe { device.text() }) else {
        return INVALID;
    };
    if !(1..=128).contains(&device.len()) {
        return INVALID;
    }
    let device = String::from(device);
    match host
        .0
        .control(move |endpoint| endpoint.register_notifications(device, move || port.signal()))
    {
        Ok(result) => result.map_or_else(storage, |()| OK),
        Err(error) => failure(error),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_unregister_notifications(host: *mut KibbleHost) -> i32 {
    // SAFETY: the embedding owner serializes calls and keeps the host live.
    let Some(host) = (unsafe { host.as_ref() }) else {
        return INVALID;
    };
    host.0
        .control(|endpoint| endpoint.unregister_notifications())
        .map_or_else(failure, |()| OK)
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase")]
enum Request {
    Targets,
    Next {
        target: NotificationTarget,
        visibility: NotificationVisibility,
    },
    Acknowledge {
        target: NotificationTarget,
        sequence: i64,
    },
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_notifications(
    host: *mut KibbleHost,
    request: Bytes,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the embedding owner keeps these synchronous inputs live.
    let (Some(host), Ok(request), Some(output)) = (
        unsafe { host.as_ref() },
        unsafe { request.borrow() },
        output,
    ) else {
        return INVALID;
    };
    if request.len() > 64 * 1024 {
        return INVALID;
    }
    let Ok(request) = serde_json::from_slice::<Request>(request) else {
        return INVALID;
    };
    let result = host.0.control(move |endpoint| {
        match request {
            Request::Targets => serde_json::to_vec(&endpoint.notification_targets()?),
            Request::Next { target, visibility } => {
                serde_json::to_vec(&endpoint.next_notification(&target, &visibility)?)
            }
            Request::Acknowledge { target, sequence } => {
                endpoint.acknowledge_notification(&target, sequence)?;
                return Ok(std::vec::Vec::new());
            }
        }
        .map_err(|_| Error::Codec)
    });
    match result {
        Ok(Ok(reply)) => {
            deliver(output, user, &reply);
            OK
        }
        Ok(Err(error)) => storage(error),
        Err(error) => failure(error),
    }
}

fn storage(error: Error) -> i32 {
    match error {
        Error::StaleAccount => PROVIDER_INACTIVE,
        Error::Conflict => PROVIDER_CONFLICT,
        Error::Invalid | Error::NotAuthorized => INVALID,
        _ => FAILED,
    }
}
