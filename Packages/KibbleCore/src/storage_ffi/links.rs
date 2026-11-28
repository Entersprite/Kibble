use super::{Bytes, Error, Limits, OperationBirth, Read, Status, Storage, c_void, read_value};
use crate::storage::RegistryLink;

#[repr(C)]
pub struct Link {
    id: Bytes,
    principal: Bytes,
    device: Bytes,
    operation: Bytes,
    record: Bytes,
    phase: Bytes,
    birth: f64,
    has_birth: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_links(
    db: *mut c_void,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection and keeps the callback context live.
        unsafe { Storage::borrow(db)?.registry_links(|row| read_value(context, read, row)) }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_link(
    db: *mut c_void,
    id: Bytes,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection, ID buffer, and callback context.
        unsafe {
            Storage::borrow(db)?.registry_link(id.borrow()?, |row| read_value(context, read, row))
        }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_save_link(
    db: *mut c_void,
    link: Link,
    context: *mut c_void,
    validate: Option<Read>,
) -> Status {
    Status::result((|| {
        let validate = validate.ok_or(Error::Codec)?;
        // SAFETY: the host retains the connection, buffers and validation context.
        unsafe {
            let link = RegistryLink {
                id: link.id.borrow()?,
                principal: link.principal.borrow()?,
                device: link.device.borrow()?,
                operation: link.operation.borrow()?,
                record: link.record.borrow()?,
                phase: link.phase.borrow()?,
                born_at: link.has_birth.then_some(link.birth),
            };
            Storage::borrow(db)?.save_registry_link(&link, |row| read_value(context, validate, row))
        }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_prune_links(
    db: *mut c_void,
    limits: Limits,
    now: f64,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection and keeps the callback context live.
        unsafe {
            Storage::borrow(db)?
                .prune_registry_links(limits, now, |id| read_value(context, read, id))
        }
    })())
}

#[repr(C)]
pub struct Admission {
    id: Bytes,
    principal: Bytes,
    birth: f64,
    birth_kind: u32,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_admit_link(
    db: *mut c_void,
    admission: Admission,
    limits: Limits,
    now: f64,
) -> Status {
    let birth = match admission.birth_kind {
        0 => OperationBirth::Legacy,
        1 => OperationBirth::Timed(admission.birth),
        _ => OperationBirth::Invalid,
    };
    // SAFETY: the host owns the connection and retains the ID buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.admit_registry_link(
            admission.id.borrow()?,
            admission.principal.borrow()?,
            birth,
            limits,
            now,
        )
    })())
}
