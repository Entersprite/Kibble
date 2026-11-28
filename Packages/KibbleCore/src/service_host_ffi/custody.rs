use super::{Bytes, Output};
use crate::channel_http::{CookieStore, CredentialUnavailable};
use core::ffi::c_void;
use reqwest::{Url, header::HeaderValue};
use std::{string::String, vec::Vec};

type Get = extern "C" fn(*mut c_void, Bytes, Output, *mut c_void) -> i32;
type Absorb = extern "C" fn(*mut c_void, Bytes, *const Bytes, usize) -> i32;
type Release = extern "C" fn(*mut c_void);

const MAX_COOKIE_HEADER: usize = 64 * 1024;

#[repr(C)]
pub(super) struct Callbacks {
    user: *mut c_void,
    get: Option<Get>,
    absorb: Option<Absorb>,
    release: Option<Release>,
}

pub(super) struct Port {
    user: *mut c_void,
    get: Get,
    absorb: Absorb,
    release: Release,
}

// The embedding host retains the port once and promises its callbacks can run
// on the service thread. Ownership moves to that thread with the request.
// Rust never reads the opaque user pointer or calls the port concurrently.
unsafe impl Send for Port {}

impl Port {
    pub(super) fn new(callbacks: Callbacks) -> Option<Self> {
        let release = callbacks.release?;
        match (callbacks.get, callbacks.absorb) {
            (Some(get), Some(absorb)) => Some(Self {
                user: callbacks.user,
                get,
                absorb,
                release,
            }),
            _ => {
                release(callbacks.user);
                None
            }
        }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        (self.release)(self.user);
    }
}

impl CookieStore for Port {
    fn cookie_header(&mut self, scope: &Url) -> Result<Option<String>, CredentialUnavailable> {
        let mut value = Ok(None);
        let status = (self.get)(
            self.user,
            bytes(scope.as_str().as_bytes()),
            store_header,
            core::ptr::from_mut(&mut value).cast(),
        );
        if status != 0 {
            return Err(CredentialUnavailable);
        }
        value
    }

    fn absorb(&mut self, scope: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        let fields: Vec<_> = fields.iter().map(|field| bytes(field.as_bytes())).collect();
        let status = (self.absorb)(
            self.user,
            bytes(scope.as_str().as_bytes()),
            fields.as_ptr(),
            fields.len(),
        );
        if status != 0 {
            return Err(CredentialUnavailable);
        }
        Ok(())
    }
}

extern "C" fn store_header(user: *mut c_void, header: Bytes) {
    // SAFETY: the cookie callback borrows this out value synchronously and
    // lends one readable header to this writer before it returns.
    let result = unsafe { &mut *user.cast::<Result<Option<String>, CredentialUnavailable>>() };
    if header.size > MAX_COOKIE_HEADER || !matches!(result, Ok(None)) {
        *result = Err(CredentialUnavailable);
        return;
    }
    *result = unsafe { header.text() }
        .map(|header| Some(header.into()))
        .map_err(|_| CredentialUnavailable);
}

fn bytes(value: &[u8]) -> Bytes {
    Bytes {
        data: value.as_ptr(),
        size: value.len(),
    }
}
