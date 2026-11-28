use super::{Bytes, Error, OptionalBytes, Status, Storage, borrow_array, c_void};
use crate::storage::ProjectionState;

#[repr(C)]
pub struct State {
    key: Bytes,
    value: OptionalBytes,
    count: i64,
    kind: u8,
    flag: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_write_projection_state(
    db: *mut c_void,
    state: State,
) -> Status {
    // SAFETY: the host owns the live connection and buffers for this call.
    Status::result((|| unsafe {
        let value = state.value.borrow()?;
        let required = || value.ok_or(Error::Invalid);
        let update = match state.kind {
            1 => ProjectionState::Connection(required()?),
            2 => ProjectionState::LocalMember(required()?),
            3 => ProjectionState::LastError(value),
            4 => ProjectionState::Availability(required()?),
            5 => ProjectionState::MeetingLoading(state.flag),
            6 => ProjectionState::MentionBackfill {
                running: state.flag,
                failed: state.count,
            },
            7 => ProjectionState::ResourceSync {
                key: state.key.borrow()?,
                value,
            },
            8 => ProjectionState::ClearEphemeral { idle: required()? },
            _ => return Err(Error::Invalid),
        };
        Storage::borrow(db)?.write_projection_state(update)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_meeting_metadata(
    db: *mut c_void,
    conversation: Bytes,
    kind: Bytes,
    value: OptionalBytes,
) -> Status {
    // SAFETY: the host owns the live connection and all input buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_meeting_metadata(
            conversation.borrow()?,
            kind.borrow()?,
            value.borrow()?,
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_replace_pins(
    db: *mut c_void,
    conversation: Bytes,
    value: Bytes,
) -> Status {
    // SAFETY: the host owns the live connection and all input buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.replace_pins(conversation.borrow()?, value.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_invalidate_replica_history(db: *mut c_void) -> Status {
    // SAFETY: the host keeps the live connection serialized until return.
    Status::result((|| unsafe {
        Storage::borrow(db)?.invalidate_replica_history()
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_invalidate_conversation_history(
    db: *mut c_void,
    ids: *const Bytes,
    count: usize,
) -> Status {
    // SAFETY: the host owns the serialized connection and the live ID array and buffers.
    Status::result((|| unsafe {
        let ids = borrow_array(ids, count)?.iter().map(|id| id.borrow());
        Storage::borrow(db)?.invalidate_conversation_history(ids)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_reconcile_thread(
    db: *mut c_void,
    conversation: Bytes,
    thread: Bytes,
    keeping: *const Bytes,
    count: usize,
) -> Status {
    // SAFETY: the host owns the serialized connection and all live IDs and buffers.
    Status::result((|| unsafe {
        let keeping = borrow_array(keeping, count)?.iter().map(|id| id.borrow());
        Storage::borrow(db)?.reconcile_thread(conversation.borrow()?, thread.borrow()?, keeping)
    })())
}
