use super::{
    Bytes, EquivalentID, Error, OptionalBytes, OptionalTime, Status, Storage, borrow_array, c_void,
};
use crate::storage::{Conversation, ConversationWrite};

#[repr(C)]
pub struct Snapshot {
    id: Bytes,
    kind: Bytes,
    title: OptionalBytes,
    avatar: OptionalBytes,
    last_activity: OptionalTime,
    mute_until: OptionalTime,
    notification_level: Bytes,
    last_read: OptionalTime,
    marked_unread: OptionalTime,
    cleared_before: OptionalTime,
    latest_root: OptionalTime,
    meeting: OptionalBytes,
    unread_count: i64,
    member_count: i64,
    has_member_count: bool,
    has_unread: bool,
    muted: bool,
    threaded: bool,
    replies_enabled: bool,
    has_unread_thread: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_write_conversation(
    db: *mut c_void,
    value: Snapshot,
    mode: u8,
    members: *const Bytes,
    count: usize,
    equivalent: Option<EquivalentID>,
) -> Status {
    let write = match mode {
        0 => ConversationWrite::Snapshot,
        1 => ConversationWrite::Classification,
        2 => ConversationWrite::Restore,
        _ => return Status::result(Err(Error::Invalid)),
    };
    // SAFETY: the caller keeps the connection, buffers and member list live.
    Status::result((|| unsafe {
        let members = borrow_array(members, count)?.iter().map(|id| id.borrow());
        let snapshot = Conversation {
            id: value.id.borrow()?,
            kind: value.kind.borrow()?,
            title: value.title.borrow()?,
            avatar: value.avatar.borrow()?,
            last_activity: value.last_activity.get(),
            mute_until: value.mute_until.get(),
            notification_level: value.notification_level.borrow()?,
            last_read: value.last_read.get(),
            marked_unread: value.marked_unread.get(),
            cleared_before: value.cleared_before.get(),
            latest_root: value.latest_root.get(),
            meeting: value.meeting.borrow()?,
            unread_count: value.unread_count,
            member_count: value.has_member_count.then_some(value.member_count),
            has_unread: value.has_unread,
            muted: value.muted,
            threaded: value.threaded,
            replies_enabled: value.replies_enabled,
            has_unread_thread: value.has_unread_thread,
        };
        Storage::borrow(db)?.write_conversation(snapshot, write, members, compare(equivalent))
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_retain_conversations(
    db: *mut c_void,
    ids: *const Bytes,
    count: usize,
) -> Status {
    // SAFETY: the caller owns the serialized connection and the live list of IDs.
    Status::result((|| unsafe {
        let ids = borrow_array(ids, count)?.iter().map(|id| id.borrow());
        Storage::borrow(db)?.retain_conversations(ids)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_replace_membership(
    db: *mut c_void,
    conversation: Bytes,
    members: *const Bytes,
    count: usize,
    equivalent: Option<EquivalentID>,
) -> Status {
    // SAFETY: the caller owns the serialized connection and all live ID buffers.
    Status::result((|| unsafe {
        let members = borrow_array(members, count)?.iter().map(|id| id.borrow());
        Storage::borrow(db)?.replace_membership(
            conversation.borrow()?,
            members,
            compare(equivalent),
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_remove_conversation(
    db: *mut c_void,
    id: Bytes,
    before: OptionalTime,
) -> Status {
    // SAFETY: the caller owns the serialized connection and the ID buffer.
    Status::result((|| unsafe {
        Storage::borrow(db)?.remove_conversation(id.borrow()?, before.get())
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_conversation_unread_mark(
    db: *mut c_void,
    id: Bytes,
    at: OptionalTime,
) -> Status {
    // SAFETY: the caller owns the serialized connection and the ID buffer.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_conversation_unread_mark(id.borrow()?, at.get())
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_conversation_notifications(
    db: *mut c_void,
    id: Bytes,
    level: OptionalBytes,
    muted: bool,
    has_muted: bool,
    mute_until: OptionalTime,
) -> Status {
    // SAFETY: the caller owns the serialized connection and all live buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.set_conversation_notifications(
            id.borrow()?,
            level.borrow()?,
            has_muted.then_some(muted),
            mute_until.get(),
        )
    })())
}

fn compare(equivalent: Option<EquivalentID>) -> impl Fn(&[u8], &[u8]) -> bool {
    move |left, right| {
        equivalent.map_or_else(
            || left == right,
            |equals| {
                // SAFETY: the borrowed strings remain live for this synchronous comparison.
                unsafe { equals(Bytes::from_slice(left), Bytes::from_slice(right)) }
            },
        )
    }
}
