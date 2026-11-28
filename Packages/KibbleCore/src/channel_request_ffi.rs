use crate::channel_request::{Forward, Poll, Request};
use crate::utf8::utf8_scalar_width;
use core::{ffi::c_void, slice, str};

#[repr(C)]
pub struct Text {
    bytes: *const u8,
    len: usize,
}

impl Text {
    unsafe fn borrow(&self) -> Option<&str> {
        let bytes = if self.len == 0 {
            &[]
        } else if self.bytes.is_null() || self.len > isize::MAX as usize {
            return None;
        } else {
            // SAFETY: the caller lends initialized bytes for the whole call.
            unsafe { slice::from_raw_parts(self.bytes, self.len) }
        };
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let width = utf8_scalar_width(remaining).ok().flatten()?;
            remaining = remaining.get(width..)?;
        }
        // SAFETY: the full input was checked scalar by scalar.
        Some(unsafe { str::from_utf8_unchecked(bytes) })
    }
}

#[repr(C)]
pub struct Fields {
    sid: Text,
    value: Text,
    aid: i64,
    rid: i64,
    offset: i64,
    kind: u8,
    active: bool,
}

type Append = unsafe extern "C" fn(*mut c_void, u8, *const u8, usize);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_channel_write_request(
    fields: *const Fields,
    context: *mut c_void,
    append: Option<Append>,
) -> bool {
    // SAFETY: a non-null pointer is borrowed until the call returns.
    let (Some(fields), Some(append)) = (unsafe { fields.as_ref() }, append) else {
        return false;
    };
    // SAFETY: the ABI borrows both text buffers for the duration of this call.
    let (Some(sid), Some(value)) = (unsafe { fields.sid.borrow() }, unsafe {
        fields.value.borrow()
    }) else {
        return false;
    };
    let poll = Poll {
        sid,
        aid: fields.aid,
        cache_buster: value,
    };
    let forward = Forward {
        sid,
        aid: fields.aid,
        rid: fields.rid,
        offset: fields.offset,
    };
    let request = match fields.kind {
        0 => Request::Register,
        1 => Request::Handshake {
            rid: fields.rid,
            cache_buster: value,
        },
        2 => Request::Acknowledge(poll),
        3 => Request::Reopen(poll),
        4 => Request::Ping {
            forward,
            active: fields.active,
        },
        5 => Request::Subscribe {
            forward,
            event_json: value,
        },
        _ => return false,
    };
    let write = |part, bytes: &[u8]| {
        // SAFETY: the callback consumes the bytes synchronously.
        unsafe { append(context, part, bytes.as_ptr(), bytes.len()) }
    };
    let metadata = request.metadata();
    write(0, metadata.path.as_bytes());
    write(1, metadata.trace_label.as_bytes());
    if let Some(content_type) = metadata.content_type {
        write(2, content_type.as_bytes());
    }
    request.write_query(|bytes| write(3, bytes));
    request.write_body(|bytes| write(4, bytes));
    true
}
