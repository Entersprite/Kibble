use super::{Bytes, EquivalentID, Error, OptionalBytes, Status, Storage, c_void};
use crate::storage::{MessageIdentity, MessageRow};

#[repr(C)]
pub struct Identity {
    id: Bytes,
    conversation: Bytes,
    local_id: OptionalBytes,
    created_at: f64,
}

impl Identity {
    unsafe fn borrow(&self) -> Result<MessageIdentity<'_>, Error> {
        // SAFETY: the host holds each input byte buffer for this call.
        unsafe {
            Ok(MessageIdentity {
                id: self.id.borrow()?,
                conversation: self.conversation.borrow()?,
                local_id: self.local_id.borrow()?,
                created_at: self.created_at,
            })
        }
    }
}

#[repr(C)]
pub struct Message {
    identity: Identity,
    thread: Bytes,
    sender: Bytes,
    text: Bytes,
    reactions: Bytes,
    attachments: Bytes,
    mentions: Bytes,
    links: Bytes,
    cards: Bytes,
    call_status: OptionalBytes,
    call_metadata: OptionalBytes,
    content: OptionalBytes,
    activity: OptionalBytes,
    edited_at: f64,
    has_edit: bool,
    deleted: bool,
    reply: bool,
}

impl Message {
    unsafe fn borrow(&self) -> Result<MessageRow<'_>, Error> {
        // SAFETY: all borrowed buffers remain live for the synchronous write.
        unsafe {
            Ok(MessageRow {
                identity: self.identity.borrow()?,
                thread: self.thread.borrow()?,
                sender: self.sender.borrow()?,
                text: self.text.borrow()?,
                reactions: self.reactions.borrow()?,
                attachments: self.attachments.borrow()?,
                mentions: self.mentions.borrow()?,
                links: self.links.borrow()?,
                cards: self.cards.borrow()?,
                call_status: self.call_status.borrow()?,
                call_metadata: self.call_metadata.borrow()?,
                content: self.content.borrow()?,
                activity: self.activity.borrow()?,
                edited_at: self.has_edit.then_some(self.edited_at),
                deleted: self.deleted,
                reply: self.reply,
            })
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_prepare_message(
    db: *mut c_void,
    message: Identity,
) -> Status {
    // SAFETY: the host owns the live connection and message buffers for this call.
    let result = (|| unsafe { Storage::borrow(db)?.prepare_message(&message.borrow()?) })();
    match result {
        Ok(true) => Status::result(Ok(())),
        Ok(false) => Status {
            code: 12,
            sqlite_code: 0,
        },
        Err(error) => Status::result(Err(error)),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_persist_message(
    db: *mut c_void,
    message: Message,
) -> Status {
    // SAFETY: the host owns the live connection and message buffers for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.persist_message(&message.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_verify_message_history(
    db: *mut c_void,
    id: Bytes,
) -> Status {
    // SAFETY: the host owns the live connection and ID buffer for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.verify_message_history(id.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_advance_message_activity(
    db: *mut c_void,
    message: Identity,
) -> Status {
    // SAFETY: the host owns the live connection and message buffers for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.advance_message_activity(&message.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_tombstone_message(db: *mut c_void, id: Bytes) -> Status {
    // SAFETY: the host owns the live connection and ID buffer for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.tombstone_message(id.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_reactions(
    db: *mut c_void,
    id: Bytes,
    reactions: Bytes,
) -> Status {
    // SAFETY: the host owns the live connection and input buffers for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_reactions(id.borrow()?, reactions.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_invalidate_pins(
    db: *mut c_void,
    conversation: Bytes,
) -> Status {
    // SAFETY: the host owns the live connection and ID buffer for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.invalidate_pins(conversation.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_read_state(
    db: *mut c_void,
    conversation: Bytes,
    at: f64,
    unread: i64,
) -> Status {
    // SAFETY: the connection and conversation ID stay live for the call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_read_state(conversation.borrow()?, at, unread)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_mark_unread(
    db: *mut c_void,
    conversation: Bytes,
    sender: Bytes,
    at: f64,
    equivalent_id: Option<EquivalentID>,
) -> Status {
    // SAFETY: the host owns the connection and inputs until the function returns.
    Status::result((|| unsafe {
        Storage::borrow(db)?.mark_unread(
            conversation.borrow()?,
            sender.borrow()?,
            at,
            |left, right| {
                equivalent_id.is_some_and(|compare| {
                    compare(Bytes::from_slice(left), Bytes::from_slice(right))
                })
            },
        )
    })())
}
