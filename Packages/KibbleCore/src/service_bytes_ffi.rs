use core::ffi::c_void;

#[repr(C)]
pub(super) struct Bytes {
    bytes: *const u8,
    count: usize,
}

impl Bytes {
    pub(super) unsafe fn borrow(&self) -> Option<&[u8]> {
        if self.count == 0 {
            return Some(&[]);
        }
        if self.bytes.is_null() || self.count > isize::MAX as usize {
            return None;
        }
        // SAFETY: the caller holds this input buffer for the complete call.
        Some(unsafe { core::slice::from_raw_parts(self.bytes, self.count) })
    }
}

pub(super) type Append = unsafe extern "C" fn(context: *mut c_void, bytes: *const u8, count: usize);
