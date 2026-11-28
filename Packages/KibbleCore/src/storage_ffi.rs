use crate::storage::{
    Completion, Error, Limits, OperationBirth, Recovery, RecoveryCodec, Reservation, Storage,
};
use core::{ffi::c_void, mem::size_of, slice};

mod activity;
mod conversations;
mod journal;
mod links;
mod media;
mod members;
mod messages;
mod notifications;
mod policy;
mod projection;
mod projection_reads;
mod provider;
mod registry;
mod registry_schema;
mod schema;

#[repr(C)]
pub struct Bytes {
    data: *const u8,
    count: usize,
}

#[repr(C)]
pub struct OptionalBytes {
    bytes: Bytes,
    present: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OptionalTime {
    value: f64,
    present: bool,
}

impl OptionalTime {
    fn get(self) -> Option<f64> {
        self.present.then_some(self.value)
    }
}

impl OptionalBytes {
    fn from_slice(bytes: Option<&[u8]>) -> Self {
        Self {
            bytes: Bytes::from_slice(bytes.unwrap_or_default()),
            present: bytes.is_some(),
        }
    }

    unsafe fn borrow(&self) -> Result<Option<&[u8]>, Error> {
        // SAFETY: a present input is borrowed for the synchronous call.
        self.present
            .then(|| unsafe { self.bytes.borrow() })
            .transpose()
    }
}

impl Bytes {
    fn from_slice(data: &[u8]) -> Self {
        Self {
            data: data.as_ptr(),
            count: data.len(),
        }
    }

    unsafe fn borrow(&self) -> Result<&[u8], Error> {
        if self.count == 0 {
            return Ok(&[]);
        }
        if self.data.is_null() || self.count > isize::MAX as usize {
            return Err(Error::Invalid);
        }
        // SAFETY: host supplies a live buffer for this input or codec result.
        Ok(unsafe { slice::from_raw_parts(self.data, self.count) })
    }
}

unsafe fn borrow_array<'a, T>(data: *const T, count: usize) -> Result<&'a [T], Error> {
    if count == 0 {
        return Ok(&[]);
    }
    if !data.is_aligned() || data.is_null() || count > isize::MAX as usize / size_of::<T>() {
        return Err(Error::Invalid);
    }
    // SAFETY: the caller supplies a live C array of the stated length.
    Ok(unsafe { slice::from_raw_parts(data, count) })
}

#[repr(C)]
pub struct Status {
    code: u32,
    sqlite_code: i32,
}

impl Status {
    fn result(result: Result<(), Error>) -> Self {
        let (code, sqlite_code) = match result {
            Ok(()) => (0, 0),
            Err(Error::Sqlite(code)) => (1, code),
            Err(Error::Conflict) => (2, 0),
            Err(Error::Unknown) => (3, 0),
            Err(Error::Expired) => (4, 0),
            Err(Error::Invalid) => (5, 0),
            Err(Error::Overloaded) => (6, 0),
            Err(Error::Codec) => (7, 0),
            Err(Error::ResynchronizationRequired) => (9, 0),
            Err(Error::NotAuthorized) => (10, 0),
            Err(Error::StaleAccount) => (13, 0),
            Err(Error::FrameTooLarge) => (14, 0),
            Err(Error::HistoryUnavailable) => (15, 0),
            Err(Error::HistoryExhausted) => (16, 0),
            Err(Error::PinSnapshotTooLarge) => (17, 0),
            Err(Error::IncompatibleVersion) => (18, 0),
            Err(Error::RevisionConflict) => (19, 0),
        };
        Self { code, sqlite_code }
    }
}

type Read = unsafe extern "C" fn(*mut c_void, Bytes) -> bool;
type Clock = unsafe extern "C" fn(*mut c_void) -> f64;
type EquivalentID = unsafe extern "C" fn(Bytes, Bytes) -> bool;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_operation(
    db: *mut c_void,
    id: Bytes,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the caller owns the database queue and keeps inputs and context alive.
        unsafe {
            Storage::borrow(db)?.operation(id.borrow()?, |value| read_value(context, read, value))
        }
    })();
    Status::result(result)
}

#[repr(C)]
pub struct Reserve {
    id: Bytes,
    intent: Bytes,
    accepted: Bytes,
    birth: f64,
    birth_kind: u32,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_reserve(
    db: *mut c_void,
    input: Reserve,
    limits: Limits,
    context: *mut c_void,
    read: Option<Read>,
    clock: Option<Clock>,
) -> Status {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        let clock = clock.ok_or(Error::Codec)?;
        // SAFETY: inputs and the connection are borrowed for this synchronous call.
        unsafe {
            Storage::borrow(db)?.reserve(
                Reservation {
                    id: input.id.borrow()?,
                    intent: input.intent.borrow()?,
                    accepted: input.accepted.borrow()?,
                    birth: match input.birth_kind {
                        0 => OperationBirth::Legacy,
                        1 => OperationBirth::Timed(input.birth),
                        _ => OperationBirth::Invalid,
                    },
                },
                limits,
                || clock(context),
                |value| read_value(context, read, value),
            )
        }
    })();
    Status::result(result)
}

unsafe fn read_value(context: *mut c_void, read: Read, value: &[u8]) -> Result<(), Error> {
    // SAFETY: the host retains the context. The value is borrowed just for the callback.
    if unsafe { read(context, Bytes::from_slice(value)) } {
        Ok(())
    } else {
        Err(Error::Codec)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_finish(
    db: *mut c_void,
    id: Bytes,
    value: Bytes,
    unknown: Bytes,
    maximum_bytes: i64,
) -> Status {
    // SAFETY: the caller owns the connection and all byte buffers for the call.
    let result = (|| unsafe {
        Storage::borrow(db)?.finish(
            id.borrow()?,
            value.borrow()?,
            unknown.borrow()?,
            maximum_bytes,
        )
    })();
    match result {
        Ok(Completion::Stored) => Status::result(Ok(())),
        Ok(Completion::Uncertain) => Status {
            code: 8,
            sqlite_code: 0,
        },
        Err(error) => Status::result(Err(error)),
    }
}

#[repr(C)]
pub struct Replacement {
    id: Bytes,
    value: Bytes,
    valid: bool,
}

type Inspect = unsafe extern "C" fn(*mut c_void, Bytes) -> Replacement;

struct Codec {
    context: *mut c_void,
    inspect: Inspect,
    replacement: Option<Replacement>,
}

impl RecoveryCodec for Codec {
    fn recover(&mut self, bytes: &[u8]) -> Result<Option<Recovery<'_>>, Error> {
        // SAFETY: the host callback copies from this live row. Any output buffers
        // stay valid until the next callback or until Rust returns to the host.
        let output = unsafe { (self.inspect)(self.context, Bytes::from_slice(bytes)) };
        if !output.valid {
            return Err(Error::Codec);
        }
        if output.value.count == 0 {
            return Ok(None);
        }
        let replacement = self.replacement.insert(output);
        // SAFETY: using the host-owned output only until the next call to recover.
        unsafe {
            Ok(Some(Recovery {
                id: replacement.id.borrow()?,
                unknown: replacement.value.borrow()?,
            }))
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_recover(
    db: *mut c_void,
    context: *mut c_void,
    inspect: Option<Inspect>,
) -> Status {
    let result = (|| {
        let inspect = inspect.ok_or(Error::Codec)?;
        let mut codec = Codec {
            context,
            inspect,
            replacement: None,
        };
        // SAFETY: the live connection and callback context are exclusive to this call.
        unsafe { Storage::borrow(db)?.recover_operations(&mut codec) }
    })();
    Status::result(result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_prune(db: *mut c_void, limits: Limits, now: f64) -> Status {
    // SAFETY: the live connection is exclusive to this call.
    Status::result(unsafe { Storage::borrow(db) }.and_then(|mut store| store.prune(limits, now)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_append_journal(
    db: *mut c_void,
    event: Bytes,
    live: bool,
    retention: i64,
    maximum_age: f64,
    now: f64,
) -> Status {
    // SAFETY: the database and event bytes remain alive for this call.
    let result = (|| unsafe {
        Storage::borrow(db)?.append_journal(event.borrow()?, live, retention, maximum_age, now)
    })();
    Status::result(result)
}
