use crate::{
    channel_json::{self, Aid, Error},
    ffi::inspect,
};
use core::ffi::c_void;

#[repr(C)]
#[derive(Default)]
pub struct Outcome {
    index: usize,
    start: usize,
    end: usize,
    status: u8,
    escaped: u8,
}

fn refusal(error: Error) -> Outcome {
    let (status, index) = match error {
        Error::RequiresCodec => (1, 0),
        Error::NotAnArrayOfArrays => (2, 0),
        Error::MalformedArray(index) => (3, index),
        Error::NonIntegerAid(index) => (4, index),
        Error::NoSessionIdentifier => (5, 0),
    };
    Outcome {
        status,
        index,
        ..Outcome::default()
    }
}

#[repr(C)]
pub struct Entry {
    aid: i64,
    aid_start: usize,
    aid_end: usize,
    payload_start: usize,
    payload_end: usize,
}

type ReadEntry = unsafe extern "C" fn(*mut c_void, Entry);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_channel_json_arrays(
    input: *const u8,
    len: usize,
    context: *mut c_void,
    read: Option<ReadEntry>,
) -> Outcome {
    let Some(read) = read else {
        return refusal(Error::RequiresCodec);
    };
    // SAFETY: the input and callback context are live for this synchronous call.
    let result = unsafe {
        inspect(input, len, |bytes| {
            channel_json::arrays(bytes, |entry| {
                let (aid, aid_start, aid_end) = match entry.aid {
                    Aid::Integer(aid) => (aid, 0, 0),
                    Aid::Number(token) => (0, token.start, token.end),
                };
                read(
                    context,
                    Entry {
                        aid,
                        aid_start,
                        aid_end,
                        payload_start: entry.payload.start,
                        payload_end: entry.payload.end,
                    },
                );
            })
        })
    };
    result.err().map_or_else(Outcome::default, refusal)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_channel_json_session(input: *const u8, len: usize) -> Outcome {
    // SAFETY: the caller supplies a live contiguous byte buffer.
    match unsafe { inspect(input, len, channel_json::session) } {
        Ok(session) => Outcome {
            start: session.literal.start,
            end: session.literal.end,
            escaped: u8::from(session.escaped),
            ..Outcome::default()
        },
        Err(error) => refusal(error),
    }
}
