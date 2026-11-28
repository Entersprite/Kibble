use crate::reply_envelope::{self, Address, ResultKind};
use crate::service_bytes_ffi::{Append, Bytes};
use core::ffi::c_void;

#[repr(C)]
pub struct Reply {
    request_id: Bytes,
    account_id: Bytes,
    account_revision: Bytes,
    value: Bytes,
    major: u64,
    minor: u64,
    has_account: bool,
    has_revision: bool,
    kind: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_service_write_reply(
    reply: *const Reply,
    context: *mut c_void,
    append: Option<Append>,
) -> bool {
    // SAFETY: a non-null reply points to a structure borrowed for the call.
    let (Some(reply), Some(append)) = (unsafe { reply.as_ref() }, append) else {
        return false;
    };
    let kind = match reply.kind {
        0 => ResultKind::Success,
        1 => ResultKind::Failure,
        2 => ResultKind::Opaque,
        _ => return false,
    };
    let Some((address, value)) = (unsafe { borrow_reply(reply) }) else {
        return false;
    };
    reply_envelope::write(address, kind, value, |part| {
        if !part.is_empty() {
            // SAFETY: the callback consumes each borrowed slice immediately.
            unsafe { append(context, part.as_ptr(), part.len()) };
        }
    });
    true
}

unsafe fn borrow_reply(reply: &Reply) -> Option<(Address<'_>, &[u8])> {
    // SAFETY: the ABI requires the text and value bytes to live for the call.
    unsafe {
        let value = reply.value.borrow()?;
        if value.is_empty() {
            return None;
        }
        let account_id = if reply.has_account {
            Some(reply.account_id.borrow()?)
        } else {
            None
        };
        let account_revision = if reply.has_revision {
            Some(reply.account_revision.borrow()?)
        } else {
            None
        };
        Some((
            Address {
                request_id: reply.request_id.borrow()?,
                account_id,
                account_revision,
                major: reply.major,
                minor: reply.minor,
            },
            value,
        ))
    }
}
