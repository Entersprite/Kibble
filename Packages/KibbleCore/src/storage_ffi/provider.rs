use super::{Bytes, EquivalentID, Error, OptionalBytes, Read, Status, Storage, c_void, read_value};
use crate::storage::{MessageVersion, ProviderBatch, accepts_message_version};

#[repr(C)]
pub struct Batch {
    id: Bytes,
    previous: OptionalBytes,
    checkpoint: OptionalBytes,
}

impl Batch {
    unsafe fn borrow(&self) -> Result<ProviderBatch<'_>, Error> {
        // SAFETY: the host holds each present byte buffer throughout the call.
        unsafe {
            Ok(ProviderBatch {
                id: self.id.borrow()?,
                previous: self.previous.borrow()?,
                checkpoint: self.checkpoint.borrow()?,
            })
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_provider_checkpoint(
    db: *mut c_void,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the serialized connection and callback context.
        unsafe {
            Storage::borrow(db)?.provider_checkpoint(|value| read_value(context, read, value))
        }
    })();
    Status::result(result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_check_provider_batch(
    db: *mut c_void,
    batch: Batch,
    equivalent_id: Option<EquivalentID>,
) -> Status {
    // SAFETY: the host owns the connection and inputs until the function returns.
    let result = (|| unsafe {
        Storage::borrow(db)?.check_provider_batch(&batch.borrow()?, |left, right| {
            equivalent_id
                .is_some_and(|compare| compare(Bytes::from_slice(left), Bytes::from_slice(right)))
        })
    })();
    match result {
        Ok(true) => Status::result(Ok(())),
        Ok(false) => Status {
            code: 11,
            sqlite_code: 0,
        },
        Err(error) => Status::result(Err(error)),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_commit_provider_checkpoint(
    db: *mut c_void,
    batch: Batch,
) -> Status {
    // SAFETY: the host owns the connection and inputs until the function returns.
    Status::result((|| unsafe {
        Storage::borrow(db)?.commit_provider_checkpoint(&batch.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_storage_accepts_message_version(
    current: MessageVersion,
    incoming: MessageVersion,
) -> bool {
    accepts_message_version(current, incoming)
}
