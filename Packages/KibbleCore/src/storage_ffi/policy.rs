use super::{Bytes, Error, OptionalBytes, Read, Status, Storage, c_void, read_value};
use crate::storage::RegistryPolicy;

#[repr(C)]
pub struct PolicyTarget {
    principal: Bytes,
    identity: OptionalBytes,
}

impl PolicyTarget {
    unsafe fn borrow(&self) -> Result<RegistryPolicy<'_>, Error> {
        // SAFETY: identity and principal belong to the caller for the entire call.
        let (identity, principal) = unsafe { (self.identity.borrow()?, self.principal.borrow()?) };
        Ok(match identity {
            Some(identity) => RegistryPolicy::Personal {
                principal,
                identity,
            },
            None => RegistryPolicy::Default { principal },
        })
    }
}

#[repr(C)]
pub struct Revision {
    status: Status,
    revision: i64,
}

impl Revision {
    fn from_result(result: Result<i64, Error>) -> Self {
        match result {
            Ok(revision) => Self {
                status: Status::result(Ok(())),
                revision,
            },
            Err(error) => Self {
                status: Status::result(Err(error)),
                revision: 0,
            },
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_registry_policy(
    db: *mut c_void,
    target: PolicyTarget,
    context: *mut c_void,
    read: Option<Read>,
) -> Revision {
    // SAFETY: the host keeps the connection and all referenced buffers and context live.
    Revision::from_result((|| unsafe {
        let read = read.ok_or(Error::Codec)?;
        Storage::borrow(db)?
            .registry_policy(&target.borrow()?, |bytes| read_value(context, read, bytes))
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_write_registry_policy(
    db: *mut c_void,
    target: PolicyTarget,
    expected: Bytes,
    settings: Bytes,
    context: *mut c_void,
    validate: Option<Read>,
) -> Revision {
    // SAFETY: the host keeps the connection and all referenced buffers and context live.
    Revision::from_result((|| unsafe {
        let validate = validate.ok_or(Error::Codec)?;
        Storage::borrow(db)?.write_registry_policy(
            &target.borrow()?,
            expected.borrow()?,
            settings.borrow()?,
            |bytes| read_value(context, validate, bytes),
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_forget_registry_policy(
    db: *mut c_void,
    principal: Bytes,
    identity: Bytes,
) -> Status {
    // SAFETY: the host owns the live connection and key buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.forget_registry_policy(principal.borrow()?, identity.borrow()?)
    })())
}
