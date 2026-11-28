//! Embedding of the native service executor. The platform establishes session
//! authority and credential custody independently of the request bytes.

mod calls;
mod custody;
#[cfg(test)]
mod events_tests;
mod notifications;

use crate::{
    service::MAXIMUM_FRAME_BYTES,
    service_wire::host::{
        ControlHost, EndpointError, HostOpenError, LiveEventPoll, LiveEventStream,
        MAXIMUM_BINARY_HEADER_BYTES, ProviderIngressError, Session,
        runtime::{
            CustodyReport, EmbeddedHost, Error, GoogleStart, GoogleStartTarget,
            PendingBinaryRequest, PendingRequest, RequestContext,
        },
    },
    storage::Error as StorageError,
    transfer::MAXIMUM_CHUNK_BYTES,
};
use core::{ffi::c_void, slice, str};
use serde::Deserialize;
use std::{
    boxed::Box, ffi::CString, panic::catch_unwind, path::PathBuf, string::String, time::SystemTime,
    vec::Vec,
};

const OK: i32 = 0;
const OWNER_BUSY: i32 = 1;
const INVALID: i32 = 2;
const FAILED: i32 = 3;
const PROVIDER_INACTIVE: i32 = 4;
const OVERLOADED: i32 = 5;
const PROVIDER_CONFLICT: i32 = 6;
const EVENTS_PENDING: i32 = 7;
const EVENTS_CLOSED: i32 = 8;
const REQUEST_PENDING: i32 = 9;

struct KibbleHost(EmbeddedHost);
struct KibbleHostEvents(LiveEventStream);
enum KibbleHostRequest {
    Control(PendingRequest),
    Binary(PendingBinaryRequest),
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Bytes {
    data: *const u8,
    size: usize,
}

impl Bytes {
    // SAFETY contract: `data` addresses `size` readable bytes for the call.
    unsafe fn borrow(&self) -> Result<&[u8], i32> {
        if self.size == 0 {
            return Ok(&[]);
        }
        if self.data.is_null() || self.size > isize::MAX as usize {
            return Err(INVALID);
        }
        // SAFETY: the caller owns the pointed-to bytes for this call.
        Ok(unsafe { slice::from_raw_parts(self.data, self.size) })
    }

    unsafe fn text(&self) -> Result<&str, i32> {
        // SAFETY: the caller of text supplies the same live byte range.
        str::from_utf8(unsafe { self.borrow()? }).map_err(|_| INVALID)
    }
}

type Output = extern "C" fn(*mut c_void, Bytes);
type BinaryOutput = extern "C" fn(*mut c_void, Bytes, Bytes);

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_open(
    directory: Bytes,
    instance: Bytes,
    out: *mut *mut KibbleHost,
) -> i32 {
    let Some(out) = (unsafe { out.as_mut() }) else {
        return INVALID;
    };
    *out = core::ptr::null_mut();
    match catch_unwind(|| {
        // SAFETY: the caller keeps both buffers live for this synchronous call.
        let directory = PathBuf::from(unsafe { directory.text()? });
        let instance = unsafe { instance.text()? };
        if directory.as_os_str().is_empty() {
            return Err(INVALID);
        }
        if instance.is_empty() {
            EmbeddedHost::open_installation(directory)
        } else {
            EmbeddedHost::open(directory, instance.into())
        }
        .map_err(failure)
    }) {
        Ok(Ok(host)) => {
            *out = Box::into_raw(Box::new(KibbleHost(host)));
            OK
        }
        Ok(Err(status)) => status,
        Err(_) => FAILED,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_close(host: *mut KibbleHost) {
    if !host.is_null() {
        // SAFETY: close consumes exactly one pointer returned by open.
        drop(unsafe { Box::from_raw(host) });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_bind(host: *mut KibbleHost, account: Bytes, path: Bytes) -> i32 {
    // SAFETY: the host pointer and both input buffers are live for the call.
    let (Some(host), Ok(account), Ok(path)) = (
        unsafe { host.as_ref() },
        unsafe { account.text() },
        unsafe { path.text() },
    ) else {
        return INVALID;
    };
    let Ok(path) = CString::new(path) else {
        return INVALID;
    };
    let account = String::from(account);
    match host
        .0
        .control(move |endpoint| endpoint.bind_account(&account, &path))
    {
        Ok(Ok(())) => OK,
        Err(error) => failure(error),
        _ => FAILED,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    account: String,
    revision: String,
    account_index: Option<u32>,
    user_agent: String,
    api_key: String,
    xsrf_token: Option<String>,
    punctual_key: Option<String>,
    batch: Option<crate::channel_http::BatchContext>,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_start_google(
    host: *mut KibbleHost,
    bootstrap: Bytes,
    cookies: custody::Callbacks,
) -> i32 {
    let Some(cookies) = custody::Port::new(cookies) else {
        return INVALID;
    };
    // SAFETY: both inputs remain valid until this synchronous call returns.
    let (Some(host), Ok(bootstrap)) = (unsafe { host.as_ref() }, unsafe { bootstrap.borrow() })
    else {
        return INVALID;
    };
    if bootstrap.len() > 64 * 1024 {
        return INVALID;
    }
    let Ok(bootstrap) = serde_json::from_slice::<Bootstrap>(bootstrap) else {
        return INVALID;
    };
    let start = GoogleStart {
        account: bootstrap.account,
        revision: bootstrap.revision,
        account_index: bootstrap.account_index,
        user_agent: bootstrap.user_agent,
        api_key: bootstrap.api_key,
        xsrf_token: bootstrap.xsrf_token,
        punctual_key: bootstrap.punctual_key,
        batch: bootstrap.batch,
    };
    host.0
        .start_google(start, cookies)
        .map_or_else(failure, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_stop_google(host: *mut KibbleHost, account: Bytes) -> i32 {
    // SAFETY: both inputs remain valid until this synchronous call returns.
    let (Some(host), Ok(account)) = (unsafe { host.as_ref() }, unsafe { account.text() }) else {
        return INVALID;
    };
    host.0
        .stop_google(account.into())
        .map_or_else(failure, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_google_start_targets(
    host: *mut KibbleHost,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the platform serializes access to the live host pointer.
    let (Some(host), Some(output)) = (unsafe { host.as_ref() }, output) else {
        return INVALID;
    };
    let records = match host.0.google_start_targets() {
        Ok(records) => records,
        Err(error) => return failure(error),
    };
    match serde_json::to_vec(&records) {
        Ok(bytes) => deliver_frame(output, user, &bytes),
        Err(_) => FAILED,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_google_preparation_lost_authentication(
    host: *mut KibbleHost,
    target: Bytes,
) -> i32 {
    // SAFETY: both inputs remain valid until this synchronous call returns.
    let (Some(host), Ok(target)) = (unsafe { host.as_ref() }, unsafe { target.borrow() }) else {
        return INVALID;
    };
    if target.len() > MAXIMUM_FRAME_BYTES {
        return INVALID;
    }
    let Ok(target) = serde_json::from_slice::<GoogleStartTarget>(target) else {
        return INVALID;
    };
    host.0
        .google_preparation_lost_authentication(target)
        .map_or_else(failure, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_enable_account_custody(host: *mut KibbleHost) -> i32 {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return INVALID;
    };
    host.0
        .enable_account_custody()
        .map_or_else(failure, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_next_custody_work(
    host: *mut KibbleHost,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    let (Some(host), Some(output)) = (unsafe { host.as_ref() }, output) else {
        return INVALID;
    };
    let work = match host.0.next_custody_work() {
        Ok(work) => work,
        Err(error) => return failure(error),
    };
    match serde_json::to_vec(&work) {
        Ok(bytes) => deliver_frame(output, user, &bytes),
        Err(_) => FAILED,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_report_custody_work(host: *mut KibbleHost, report: Bytes) -> i32 {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return INVALID;
    };
    if report.size > 16 * 1024 {
        return INVALID;
    }
    let result = unsafe { report.borrow() }
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CustodyReport>(bytes).ok());
    let Some(report) = result else {
        return INVALID;
    };
    host.0
        .report_custody_work(report)
        .map_or_else(failure, |accepted| if accepted { OK } else { INVALID })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_exchange(
    host: *mut KibbleHost,
    lane: u32,
    request: Bytes,
    session: Bytes,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the platform serializes access to the live opaque host pointer.
    let (Some(host), Some(output)) = (unsafe { host.as_ref() }, output) else {
        return INVALID;
    };
    // SAFETY: the platform owns both frame buffers until this call returns.
    let reply = unsafe {
        run_request(host, request, session, move |endpoint, request, context| {
            let now = SystemTime::now().into();
            match lane {
                0 => endpoint.handle(request, context, now),
                1 => endpoint.account_snapshot(request, context, now),
                2 => endpoint.event_page(request, context, now),
                3 => endpoint.link_capture_intent(request, context, now),
                _ => Err(EndpointError::Refused(
                    crate::service::Failure::UnsupportedOperation,
                )),
            }
        })
    };
    match reply {
        Ok(frame) => deliver_frame(output, user, &frame),
        Err(code) => deliver_failure(output, user, code),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_request_start(
    host: *mut KibbleHost,
    request: Bytes,
    session: Bytes,
    pending: *mut *mut KibbleHostRequest,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the caller lends both pointers for the duration of startup.
    let (Some(host), Some(pending), Some(output)) = (
        unsafe { host.as_ref() },
        unsafe { pending.as_mut() },
        output,
    ) else {
        return INVALID;
    };
    *pending = core::ptr::null_mut();
    let input = unsafe { decode_transport(request, session) };
    let result = input
        .and_then(|(request, session)| host.0.request(request, session).map_err(executor_code));
    match result {
        Ok(request) => {
            *pending = Box::into_raw(Box::new(KibbleHostRequest::Control(request)));
            OK
        }
        Err(code) => deliver_failure(output, user, code),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_request_next(
    pending: *mut KibbleHostRequest,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the owning Swift actor serializes polling and disposal.
    let (Some(KibbleHostRequest::Control(pending)), Some(output)) =
        (unsafe { pending.as_mut() }, output)
    else {
        return INVALID;
    };
    match pending.try_next() {
        Ok(None) => REQUEST_PENDING,
        Ok(Some(Ok(frame))) => deliver_frame(output, user, &frame),
        Ok(Some(Err(error))) => deliver_failure(output, user, endpoint_code(error)),
        Err(error) => deliver_failure(output, user, executor_code(error)),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_binary_start(
    host: *mut KibbleHost,
    header: Bytes,
    body: Bytes,
    session: Bytes,
    pending: *mut *mut KibbleHostRequest,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: all source buffers and the out slot are live for this call.
    let (Some(host), Some(pending), Some(output)) = (
        unsafe { host.as_ref() },
        unsafe { pending.as_mut() },
        output,
    ) else {
        return INVALID;
    };
    *pending = core::ptr::null_mut();
    if header.size > MAXIMUM_BINARY_HEADER_BYTES || body.size > MAXIMUM_CHUNK_BYTES {
        return deliver_failure(output, user, "frameTooLarge");
    }
    let result = unsafe { decode_transport(header, session) }.and_then(|(header, session)| {
        let body = unsafe { body.borrow() }.map_err(|_| "invalidRequest")?;
        host.0
            .binary_request(header, body.to_vec(), session)
            .map_err(executor_code)
    });
    match result {
        Ok(request) => {
            *pending = Box::into_raw(Box::new(KibbleHostRequest::Binary(request)));
            OK
        }
        Err(code) => deliver_failure(output, user, code),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_binary_next(
    pending: *mut KibbleHostRequest,
    output: Option<BinaryOutput>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: as with control requests, only the caller polls this handle.
    let (Some(KibbleHostRequest::Binary(pending)), Some(output)) =
        (unsafe { pending.as_mut() }, output)
    else {
        return INVALID;
    };
    let code = match pending.try_next() {
        Ok(None) => return REQUEST_PENDING,
        Ok(Some(Ok(frame))) => {
            output(user, byte_view(&frame.header), byte_view(&frame.body));
            return OK;
        }
        Ok(Some(Err(error))) => endpoint_code(error),
        Err(error) => executor_code(error),
    };
    output(user, byte_view(code.as_bytes()), byte_view(&[]));
    FAILED
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_request_close(pending: *mut KibbleHostRequest) {
    if !pending.is_null() {
        // SAFETY: close consumes exactly one pointer from request startup.
        drop(unsafe { Box::from_raw(pending) });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_events_open(
    host: *mut KibbleHost,
    request: Bytes,
    session: Bytes,
    stream: *mut *mut KibbleHostEvents,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: the caller retains the pointers and initializes exactly one out slot.
    let (Some(host), Some(stream), Some(output)) =
        (unsafe { host.as_ref() }, unsafe { stream.as_mut() }, output)
    else {
        return INVALID;
    };
    *stream = core::ptr::null_mut();
    let result = unsafe {
        run_request(host, request, session, |endpoint, request, context| {
            endpoint.open_live_events(request, context, SystemTime::now().into())
        })
    };
    match result {
        Ok(mut events) => {
            let first = core::mem::take(&mut events.initial_page);
            let status = deliver_frame(output, user, &first);
            if status == OK {
                *stream = Box::into_raw(Box::new(KibbleHostEvents(events)));
            }
            status
        }
        Err(code) => deliver_failure(output, user, code),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_events_next(
    stream: *mut KibbleHostEvents,
    output: Option<Output>,
    user: *mut c_void,
) -> i32 {
    // SAFETY: next and close are serialized by the owner of this stream.
    let (Some(stream), Some(output)) = (unsafe { stream.as_ref() }, output) else {
        return INVALID;
    };
    match stream.0.try_next() {
        LiveEventPoll::Pending => EVENTS_PENDING,
        LiveEventPoll::Frame(frame) => deliver_frame(output, user, &frame),
        LiveEventPoll::Closed => EVENTS_CLOSED,
        LiveEventPoll::AttachmentExpired => {
            deliver_failure(output, user, "clientAttachmentExpired")
        }
        LiveEventPoll::ResynchronizationRequired => {
            deliver_failure(output, user, "resynchronizationRequired")
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn kibble_host_events_close(stream: *mut KibbleHostEvents) {
    if !stream.is_null() {
        // SAFETY: close consumes exactly one opaque pointer from open.
        drop(unsafe { Box::from_raw(stream) });
    }
}

unsafe fn run_request<T: Send + 'static>(
    host: &KibbleHost,
    request: Bytes,
    session: Bytes,
    run: impl FnOnce(&mut ControlHost, &[u8], Session<'_>) -> Result<T, EndpointError> + Send + 'static,
) -> Result<T, &'static str> {
    let (request, session) = unsafe { decode_transport(request, session) }?;
    host.0
        .control(move |endpoint| session.with(|context| run(endpoint, &request, context)))
        .map_err(executor_code)?
        .map_err(endpoint_code)
}

unsafe fn decode_transport(
    request: Bytes,
    session: Bytes,
) -> Result<(Vec<u8>, RequestContext), &'static str> {
    if request.size > MAXIMUM_FRAME_BYTES {
        return Err("frameTooLarge");
    }
    if session.size > MAXIMUM_FRAME_BYTES {
        return Err("invalidRequest");
    }
    // SAFETY: both supplied buffers belong to the embedding transport for the call.
    let request = unsafe { request.borrow() }
        .map_err(|_| "invalidRequest")?
        .to_vec();
    let session = unsafe { session.borrow() }.map_err(|_| "invalidRequest")?;
    let session = serde_json::from_slice(session).map_err(|_| "invalidRequest")?;
    Ok((request, session))
}

fn executor_code(error: Error) -> &'static str {
    match error {
        Error::Busy => "overloaded",
        _ => "internalFailure",
    }
}

fn endpoint_code(error: EndpointError) -> &'static str {
    match error {
        EndpointError::Refused(failure) => failure.wire_code(),
        EndpointError::AttachmentExpired => "clientAttachmentExpired",
        EndpointError::Decode(_) => "invalidRequest",
        EndpointError::FrameTooLarge => "frameTooLarge",
        _ => "internalFailure",
    }
}

fn deliver_frame(output: Output, user: *mut c_void, frame: &[u8]) -> i32 {
    if frame.len() > MAXIMUM_FRAME_BYTES {
        return deliver_failure(output, user, "frameTooLarge");
    }
    deliver(output, user, frame);
    OK
}

fn deliver_failure(output: Output, user: *mut c_void, code: &'static str) -> i32 {
    deliver(output, user, code.as_bytes());
    FAILED
}

fn failure(error: Error) -> i32 {
    match error {
        Error::Open(HostOpenError::OwnerBusy) => OWNER_BUSY,
        Error::Provider(ProviderIngressError::Inactive) => PROVIDER_INACTIVE,
        Error::Provider(ProviderIngressError::Storage(StorageError::Conflict)) => PROVIDER_CONFLICT,
        Error::Busy => OVERLOADED,
        _ => FAILED,
    }
}

fn deliver(output: Output, user: *mut c_void, bytes: &[u8]) {
    output(user, byte_view(bytes));
}

fn byte_view(bytes: &[u8]) -> Bytes {
    Bytes {
        data: bytes.as_ptr(),
        size: bytes.len(),
    }
}
