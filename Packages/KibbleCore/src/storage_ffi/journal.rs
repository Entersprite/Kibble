use super::{Bytes, Error, Read, Status, Storage, c_void, read_value};
use crate::storage::JournalPage;

type ReadEvent = unsafe extern "C" fn(*mut c_void, u64, Bytes) -> bool;

#[repr(C)]
pub struct Checkpoint {
    status: Status,
    sequence: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_account_checkpoint(
    db: *mut c_void,
    context: *mut c_void,
    read: Option<Read>,
) -> Checkpoint {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection and callback context for this call.
        unsafe {
            Storage::borrow(db)?.account_checkpoint(|stream| read_value(context, read, stream))
        }
    })();
    Checkpoint {
        status: Status::result(result.map(|_| ())),
        sequence: result.unwrap_or_default(),
    }
}

#[repr(C)]
pub struct ReadResult {
    status: Status,
    delivered: u64,
    has_more: bool,
    replace: bool,
}

#[repr(C)]
pub struct ReplayInput {
    cursor_matches: bool,
    after: u64,
    end: u64,
    limit: i64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_read_journal(
    db: *mut c_void,
    input: ReplayInput,
    context: *mut c_void,
    read: Option<ReadEvent>,
) -> ReadResult {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection and callback context. Each
        // event slice belongs to the current SQLite row during the callback.
        unsafe {
            Storage::borrow(db)?.read_journal(
                input.cursor_matches.then_some(input.after),
                input.end,
                input.limit,
                |sequence, event| {
                    if read(context, sequence, Bytes::from_slice(event)) {
                        Ok(())
                    } else {
                        Err(Error::Codec)
                    }
                },
            )
        }
    })();
    match result {
        Ok(JournalPage::Replay {
            delivered,
            has_more,
        }) => ReadResult {
            status: Status::result(Ok(())),
            delivered,
            has_more,
            replace: false,
        },
        other => ReadResult {
            status: Status::result(other.map(|_| ())),
            delivered: input.end,
            has_more: false,
            replace: true,
        },
    }
}
