use crate::request_envelope::{self, Text};
use core::ops::Range;

#[repr(C)]
#[derive(Default)]
pub struct Field {
    start: usize,
    end: usize,
    escaped: bool,
}

impl Field {
    fn range(range: Range<usize>) -> Self {
        Self {
            start: range.start,
            end: range.end,
            escaped: false,
        }
    }
}

impl From<Text> for Field {
    fn from(text: Text) -> Self {
        Self {
            escaped: text.escaped,
            ..Self::range(text.literal)
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct Request {
    major: u64,
    minor: u64,
    request_id: Field,
    account_id: Field,
    account_revision: Field,
    deadline: Field,
    operation: Field,
    payload: Field,
    matched: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_service_inspect_request(input: *const u8, len: usize) -> Request {
    if input.is_null() || len > isize::MAX as usize {
        return Request::default();
    }
    // SAFETY: the caller supplies a live immutable buffer for this call.
    let bytes = unsafe { core::slice::from_raw_parts(input, len) };
    let Some(request) = request_envelope::inspect(bytes) else {
        return Request::default();
    };
    Request {
        major: request.major,
        minor: request.minor,
        request_id: request.request_id.into(),
        account_id: request.account_id.map(Field::from).unwrap_or_default(),
        account_revision: request
            .account_revision
            .map(Field::from)
            .unwrap_or_default(),
        deadline: request.deadline.map(Field::from).unwrap_or_default(),
        operation: request.operation.into(),
        payload: Field::range(request.payload),
        matched: true,
    }
}
