use super::{Bytes, Status, Storage, c_void};

#[repr(C)]
pub struct Initialization {
    status: Status,
    rebuild_media: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_initialize_account(
    db: *mut c_void,
    proposed_stream: Bytes,
) -> Initialization {
    // SAFETY: the caller owns the serialized connection and stream buffer.
    let result = (|| unsafe {
        Storage::borrow(db)?.initialize_account_database(proposed_stream.borrow()?)
    })();
    match result {
        Ok(value) => Initialization {
            status: Status::result(Ok(())),
            rebuild_media: value.rebuild_media,
        },
        Err(error) => Initialization {
            status: Status::result(Err(error)),
            rebuild_media: false,
        },
    }
}
