use crate::event_page::{self, Error, Event, Page};
use crate::json::{Cursor, ScanError};
use crate::service_bytes_ffi::{Append, Bytes};
use core::{ffi::c_void, mem::size_of};

impl From<ScanError> for Error {
    fn from(_: ScanError) -> Self {
        Self::InvalidPayload
    }
}

#[repr(C)]
pub struct CursorFacts {
    account_id: Bytes,
    stream_id: Bytes,
    sequence: u64,
}

impl CursorFacts {
    unsafe fn borrow(&self) -> Result<event_page::Cursor<'_>, Error> {
        // SAFETY: cursor buffers are held by the caller for the whole ABI call.
        unsafe {
            Ok(event_page::Cursor {
                account: self.account_id.borrow().ok_or(Error::InvalidPayload)?,
                stream: self.stream_id.borrow().ok_or(Error::InvalidPayload)?,
                sequence: self.sequence,
            })
        }
    }
}

#[repr(C)]
pub struct EventFacts {
    cursor: CursorFacts,
    live: bool,
}

#[repr(C)]
pub struct Input {
    checkpoint: CursorFacts,
    bodies: Bytes,
    snapshot: Bytes,
    events: *const EventFacts,
    count: usize,
    has_more: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_service_write_event_page(
    input: *const Input,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: a non-null input is borrowed from the caller until the call returns.
    let (Some(input), Some(append)) = (unsafe { input.as_ref() }, append) else {
        return 1;
    };
    // SAFETY: the synchronous callback consumes each valid slice immediately.
    let result = unsafe {
        encode(input, |chunk| {
            if !chunk.is_empty() {
                append(context, chunk.as_ptr(), chunk.len());
            }
        })
    };
    match result {
        Ok(()) => 0,
        Err(Error::InvalidPayload) => 1,
        Err(Error::FrameTooLarge) => 2,
    }
}

unsafe fn encode(input: &Input, append: impl FnMut(&[u8])) -> Result<(), Error> {
    // SAFETY: pointers and their lengths describe initialized buffers held by
    // the caller until the ABI call returns.
    let (checkpoint, bodies, snapshot, facts) = unsafe {
        let facts = if input.count == 0 {
            &[]
        } else {
            if input.events.is_null() || input.count > isize::MAX as usize / size_of::<EventFacts>()
            {
                return Err(Error::InvalidPayload);
            }
            core::slice::from_raw_parts(input.events, input.count)
        };
        (
            input.checkpoint.borrow()?,
            input.bodies.borrow().ok_or(Error::InvalidPayload)?,
            input.snapshot.borrow().ok_or(Error::InvalidPayload)?,
            facts,
        )
    };
    let mut json = Cursor::new(bodies);
    json.require(b'[')?;
    let events = facts.iter().enumerate().map(|(index, facts)| {
        if index > 0 {
            json.require(b',')?;
        }
        let value = bodies
            .get(json.value(1)?.range)
            .ok_or(Error::InvalidPayload)?;
        // SAFETY: event cursor buffers obey the same borrowing contract.
        let cursor = unsafe { facts.cursor.borrow() }?;
        Ok(Event {
            cursor,
            value,
            live: facts.live,
        })
    });
    let page = Page {
        checkpoint,
        snapshot: (!snapshot.is_empty()).then_some(snapshot),
        has_more: input.has_more,
    };
    let encoded = event_page::write(page, events, append);
    if encoded == Err(Error::InvalidPayload) {
        return encoded;
    }
    json.require(b']')?;
    json.finish()?;
    encoded
}
