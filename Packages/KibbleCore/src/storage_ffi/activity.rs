use super::{Bytes, Error, Status, Storage, borrow_array, c_void};
use crate::storage::{ReceiptPosition, ScopedTyping, ThreadChange};

#[repr(C)]
pub struct Typing {
    conversation: Bytes,
    thread: Bytes,
    member: Bytes,
    version: i64,
    has_version: bool,
    typing: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_scoped_typing(
    db: *mut c_void,
    update: Typing,
) -> Status {
    // SAFETY: the host owns the live connection and all referenced inputs.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_scoped_typing(&ScopedTyping {
            conversation: update.conversation.borrow()?,
            thread: update.thread.borrow()?,
            member: update.member.borrow()?,
            version: update.has_version.then_some(update.version),
            typing: update.typing,
        })
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_typing(
    db: *mut c_void,
    conversation: Bytes,
    member: Bytes,
    typing: bool,
) -> Status {
    // SAFETY: the host owns the live connection and both ID buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_typing(conversation.borrow()?, member.borrow()?, typing)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_clear_typing(db: *mut c_void) -> Status {
    // SAFETY: the host owns the live serialized connection.
    Status::result((|| unsafe { Storage::borrow(db)?.clear_typing() })())
}

#[repr(C)]
pub struct Position {
    member: Bytes,
    micros: i64,
    representable: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_read_receipts(
    db: *mut c_void,
    conversation: Bytes,
    enabled: bool,
    has_enabled: bool,
    positions: *const Position,
    count: usize,
) -> Status {
    // SAFETY: the host owns the live connection, ID buffers and positions array.
    Status::result((|| unsafe {
        let positions = borrow_array(positions, count)?.iter().map(|position| {
            if !position.representable {
                return Err(Error::Invalid);
            }
            Ok(ReceiptPosition {
                member: position.member.borrow()?,
                micros: position.micros,
            })
        });
        Storage::borrow(db)?.set_read_receipts(
            conversation.borrow()?,
            has_enabled.then_some(enabled),
            positions,
        )
    })())
}

#[repr(C)]
pub struct Thread {
    conversation: Bytes,
    thread: Bytes,
    timestamp: f64,
    messages: i64,
    unread: i64,
    kind: u8,
    has_value: bool,
    followed: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_apply_thread_change(
    db: *mut c_void,
    update: Thread,
) -> Status {
    let change = match update.kind {
        1 => ThreadChange::Counted {
            messages: update.messages,
            unread: update.has_value.then_some(update.unread),
        },
        2 => ThreadChange::Read(update.timestamp),
        3 => ThreadChange::MarkedUnread(update.has_value.then_some(update.timestamp)),
        4 => ThreadChange::Followed(update.followed),
        _ => return Status::result(Err(Error::Invalid)),
    };
    // SAFETY: the host owns the live connection and both ID buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.apply_thread_change(
            update.conversation.borrow()?,
            update.thread.borrow()?,
            change,
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_unread_threads(
    db: *mut c_void,
    conversation: Bytes,
    unread: bool,
) -> Status {
    // SAFETY: the host owns the live connection and conversation ID buffer.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_unread_threads(conversation.borrow()?, unread)
    })())
}
