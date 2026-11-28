use super::{Bytes, EquivalentID, Error, Read, Status, Storage, c_void, read_value};
use crate::storage::RegistryAccount;

#[repr(C)]
pub struct Account {
    id: Bytes,
    principal: Bytes,
    identity: Bytes,
}

impl Account {
    unsafe fn borrow(&self) -> Result<RegistryAccount<'_>, Error> {
        // SAFETY: the host pins all three input buffers for the call.
        unsafe {
            Ok(RegistryAccount {
                id: self.id.borrow()?,
                principal: self.principal.borrow()?,
                identity: self.identity.borrow()?,
            })
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_accounts(
    db: *mut c_void,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the connection and codec context stay live while rows are borrowed.
        unsafe { Storage::borrow(db)?.registry_accounts(|row| read_value(context, read, row)) }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_account(
    db: *mut c_void,
    id: Bytes,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host holds the connection, ID buffer, and codec context.
        unsafe {
            Storage::borrow(db)?
                .registry_account(id.borrow()?, |row| read_value(context, read, row))
        }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_save(
    db: *mut c_void,
    account: Account,
    record: Bytes,
    removing: bool,
    equivalent_id: Option<EquivalentID>,
) -> Status {
    // SAFETY: the host owns the connection and all input buffers for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.save_registry_account(
            &account.borrow()?,
            record.borrow()?,
            removing,
            |left, right| {
                equivalent_id.is_some_and(|compare| {
                    compare(Bytes::from_slice(left), Bytes::from_slice(right))
                })
            },
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_remove(
    db: *mut c_void,
    id: Bytes,
    stored: Account,
    has_stored: bool,
    equivalent_id: Option<EquivalentID>,
) -> Status {
    // SAFETY: the connection and present buffers are live throughout the call.
    Status::result((|| unsafe {
        let stored = has_stored.then(|| stored.borrow()).transpose()?;
        Storage::borrow(db)?.remove_registry_account(
            id.borrow()?,
            stored.as_ref(),
            |left, right| {
                equivalent_id.is_some_and(|compare| {
                    compare(Bytes::from_slice(left), Bytes::from_slice(right))
                })
            },
        )
    })())
}

#[repr(C)]
pub struct RemovalRevision {
    status: Status,
    revision: i64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_removal_revision(
    db: *mut c_void,
) -> RemovalRevision {
    // SAFETY: the host owns the connection for this synchronous read.
    match unsafe { Storage::borrow(db) }.and_then(|store| store.registry_removal_revision()) {
        Ok(revision) => RemovalRevision {
            status: Status::result(Ok(())),
            revision,
        },
        Err(error) => RemovalRevision {
            status: Status::result(Err(error)),
            revision: 0,
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_validate_link(
    db: *mut c_void,
    principal: Bytes,
    identity: Bytes,
    admitted: i64,
) -> Status {
    // SAFETY: the connection and supplied identities are live throughout the read.
    Status::result((|| unsafe {
        Storage::borrow(db)?.validate_registry_link(
            principal.borrow()?,
            identity.borrow()?,
            admitted,
        )
    })())
}
