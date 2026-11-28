use super::{
    Bytes, FAILED, INVALID, KibbleHost, KibbleHostRequest, OK, OVERLOADED, Output,
    PROVIDER_CONFLICT, PROVIDER_INACTIVE, deliver, deliver_failure, executor_code, failure,
    notifications::{Callbacks, Wake},
};
use crate::{
    channel_http::meet::RPC_BODY_LIMIT,
    service_wire::host::call_driver::{Device, Report, SignalRequest},
    storage::Error,
};
use core::ffi::c_void;
use serde::de::DeserializeOwned;
use std::boxed::Box;

unsafe fn decode<T: DeserializeOwned>(input: Bytes) -> Option<T> {
    // SAFETY: the embedding owner keeps the input valid for the synchronous call.
    unsafe { decode_bounded(input, 16_384) }
}

unsafe fn decode_bounded<T: DeserializeOwned>(input: Bytes, maximum: usize) -> Option<T> {
    // SAFETY: the embedding owner keeps the input valid for the synchronous call.
    let bytes = unsafe { input.borrow() }.ok()?;
    (bytes.len() <= maximum)
        .then(|| serde_json::from_slice(bytes).ok())
        .flatten()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_call_signaling_start(
    host: *mut KibbleHost,
    header: Bytes,
    body: Bytes,
    pending: *mut *mut KibbleHostRequest,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: both byte inputs and the out slot are live for startup.
    let (Some(host), Some(pending), Some(output)) = (
        unsafe { host.as_ref() },
        unsafe { pending.as_mut() },
        output,
    ) else {
        return INVALID;
    };
    *pending = core::ptr::null_mut();
    if body.size > RPC_BODY_LIMIT {
        return deliver_failure(output, user, "frameTooLarge");
    }
    let (Some(request), Ok(body)) = (unsafe { decode::<SignalRequest>(header) }, unsafe {
        body.borrow()
    }) else {
        return deliver_failure(output, user, "invalidRequest");
    };
    match host.0.call_signaling(request, body.to_vec()) {
        Ok(request) => {
            *pending = Box::into_raw(Box::new(KibbleHostRequest::Binary(request)));
            OK
        }
        Err(error) => deliver_failure(output, user, executor_code(error)),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_register_call_driver(
    host: *mut KibbleHost,
    device: Bytes,
    callbacks: Callbacks,
) -> i32 {
    let Some(port) = Wake::retain(callbacks) else {
        return INVALID;
    };
    // SAFETY: the embedding owner serializes host access and keeps both inputs live.
    let (Some(host), Some(device)) = (unsafe { host.as_ref() }, unsafe {
        decode::<Device>(device)
    }) else {
        return INVALID;
    };
    host.0
        .control(move |owner| owner.register_call_driver(device, move || port.signal()))
        .map_or_else(failure, |result| result.map_or_else(storage, |()| OK))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_unregister_call_driver(
    host: *mut KibbleHost,
    device: Bytes,
) -> i32 {
    // SAFETY: the embedding owner serializes host access and keeps both inputs live.
    let (Some(host), Some(device)) = (unsafe { host.as_ref() }, unsafe {
        decode::<Device>(device)
    }) else {
        return INVALID;
    };
    host.0
        .control(move |owner| owner.unregister_call_driver(&device))
        .map_or_else(failure, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_next_call_work(
    host: *mut KibbleHost,
    device: Bytes,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the embedding owner keeps all inputs and the callback context live.
    let (Some(host), Some(device), Some(output)) = (
        unsafe { host.as_ref() },
        unsafe { decode::<Device>(device) },
        output,
    ) else {
        return INVALID;
    };
    match host.0.control(move |owner| owner.next_call_work(&device)) {
        Ok(Ok(work)) => match serde_json::to_vec(&work) {
            Ok(bytes) => {
                deliver(output, user, &bytes);
                OK
            }
            Err(_) => FAILED,
        },
        Ok(Err(error)) => storage(error),
        Err(error) => failure(error),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_report_call_work(
    host: *mut KibbleHost,
    device: Bytes,
    report: Bytes,
) -> i32 {
    // SAFETY: the embedding owner serializes host access and keeps the inputs live.
    let (Some(host), Some(device), Some(report)) = (
        unsafe { host.as_ref() },
        unsafe { decode::<Device>(device) },
        unsafe { decode_bounded::<Report>(report, crate::service::MAXIMUM_FRAME_BYTES) },
    ) else {
        return INVALID;
    };
    host.0
        .control(move |owner| owner.report_call_work(&device, report))
        .map_or_else(failure, |result| result.map_or_else(storage, |()| OK))
}

fn storage(error: Error) -> i32 {
    match error {
        Error::StaleAccount => PROVIDER_INACTIVE,
        Error::Conflict => PROVIDER_CONFLICT,
        Error::Overloaded => OVERLOADED,
        Error::Invalid => INVALID,
        _ => FAILED,
    }
}
