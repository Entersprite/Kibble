use crate::webchannel::{Frame, inspect_frame};

#[repr(C)]
pub struct FrameResult {
    status: u32,
    payload_start: usize,
    end: usize,
}

/// `input` borrows `len` initialized bytes for this call only. A null pointer
/// is permitted when `len` is zero.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_webchannel_inspect(input: *const u8, len: usize) -> FrameResult {
    // SAFETY: the caller supplies a live, contiguous byte buffer.
    let frame = unsafe { inspect(input, len, inspect_frame) };
    let (status, payload_start, end) = match frame {
        Frame::Incomplete => (0, 0, 0),
        Frame::Complete { payload_start, end } => (1, payload_start, end),
        Frame::MalformedLength { prefix_end } => (2, 0, prefix_end),
        Frame::LengthTooLarge { prefix_end } => (3, 0, prefix_end),
        Frame::InvalidPayload => (4, 0, 0),
    };
    FrameResult {
        status,
        payload_start,
        end,
    }
}

#[repr(C)]
pub struct ProtoField {
    number: u64,
    varint: u64,
    payload_start: usize,
    end: usize,
    wire_type: u8,
}

#[repr(C)]
pub struct ProtoVarint {
    value: u64,
    end: usize,
}

/// A zero end indicates malformed or missing data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_proto_field(input: *const u8, len: usize) -> ProtoField {
    // SAFETY: the caller supplies a live, contiguous byte buffer.
    let Some(field) = (unsafe { inspect(input, len, crate::protobuf::read_field) }) else {
        return ProtoField {
            number: 0,
            varint: 0,
            payload_start: 0,
            end: 0,
            wire_type: 0,
        };
    };
    ProtoField {
        number: field.number,
        varint: field.varint,
        payload_start: field.payload_start,
        end: field.end,
        wire_type: field.wire_type,
    }
}

/// A zero end indicates malformed or missing data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_proto_varint(input: *const u8, len: usize) -> ProtoVarint {
    // SAFETY: the caller supplies a live, contiguous byte buffer.
    let (value, end) =
        unsafe { inspect(input, len, crate::protobuf::read_varint) }.unwrap_or((0, 0));
    ProtoVarint { value, end }
}

pub(super) unsafe fn inspect<T>(input: *const u8, len: usize, scan: impl FnOnce(&[u8]) -> T) -> T {
    if len == 0 {
        scan(&[])
    } else {
        // SAFETY: the caller supplies a live, contiguous byte buffer.
        scan(unsafe { core::slice::from_raw_parts(input, len) })
    }
}
