use crate::{api_wire, ffi::inspect};
use core::ffi::c_void;

type Append = unsafe extern "C" fn(*mut c_void, *const u8, usize);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_api_write_query(
    counter: i64,
    key: *const u8,
    len: usize,
    context: *mut c_void,
    append: Option<Append>,
) -> bool {
    let Some(append) = append.filter(|_| valid_buffer(key, len)) else {
        return false;
    };
    // SAFETY: the caller lends the key and consumes each segment synchronously.
    unsafe {
        inspect(key, len, |key| {
            api_wire::write_query(counter, key, |part| {
                append(context, part.as_ptr(), part.len());
            });
        });
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_api_looks_base64(bytes: *const u8, len: usize) -> bool {
    // SAFETY: the caller lends the input bytes for this call only.
    valid_buffer(bytes, len) && unsafe { inspect(bytes, len, api_wire::looks_base64) }
}

fn valid_buffer(bytes: *const u8, len: usize) -> bool {
    len == 0 || (!bytes.is_null() && len <= isize::MAX as usize)
}
