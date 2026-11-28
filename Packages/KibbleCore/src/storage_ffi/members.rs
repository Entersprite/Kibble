use super::{Bytes, Error, OptionalBytes, OptionalTime, Status, Storage, c_void};
use crate::storage::{Member, MemberClaim};

#[repr(C)]
pub struct Snapshot {
    id: Bytes,
    kind: Bytes,
    name: OptionalBytes,
    email: OptionalBytes,
    avatar: OptionalBytes,
    presence: OptionalBytes,
    dnd_until: OptionalTime,
    status: OptionalBytes,
    calendar: OptionalBytes,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_upsert_member(db: *mut c_void, value: Snapshot) -> Status {
    // SAFETY: the caller owns the serialized connection and all input buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.upsert_member(&Member {
            id: value.id.borrow()?,
            kind: value.kind.borrow()?,
            name: value.name.borrow()?,
            email: value.email.borrow()?,
            avatar: value.avatar.borrow()?,
            presence: value.presence.borrow()?,
            dnd_until: value.dnd_until.get(),
            status: value.status.borrow()?,
            calendar: value.calendar.borrow()?,
        })
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_set_member_claim(
    db: *mut c_void,
    id: Bytes,
    kind: u8,
    value: OptionalBytes,
    dnd_until: OptionalTime,
) -> Status {
    // SAFETY: the caller owns the serialized connection and all input buffers.
    Status::result((|| unsafe {
        let value = value.borrow()?;
        let claim = match kind {
            1 => MemberClaim::Presence {
                value: value.ok_or(Error::Invalid)?,
                dnd_until: dnd_until.get(),
            },
            2 => MemberClaim::Status(value),
            3 => MemberClaim::Calendar(value),
            _ => return Err(Error::Invalid),
        };
        Storage::borrow(db)?.set_member_claim(id.borrow()?, claim)
    })())
}
