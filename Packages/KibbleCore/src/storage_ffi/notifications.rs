use super::{Bytes, Error, OptionalBytes, Status, Storage, c_void};
use crate::storage::NotificationPage;

#[repr(C)]
pub struct Notification {
    sequence: i64,
    conversation: Bytes,
    message: OptionalBytes,
    position: f64,
    has_position: bool,
}

type ReadNotification = unsafe extern "C" fn(*mut c_void, Notification) -> bool;

#[repr(C)]
pub struct ReadResult {
    status: Status,
    page: NotificationPage,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_append_notification(
    db: *mut c_void,
    conversation: Bytes,
    message: OptionalBytes,
    position: f64,
    has_position: bool,
) -> Status {
    // SAFETY: the host owns the connection and input buffers for the call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.append_notification(
            conversation.borrow()?,
            message.borrow()?,
            has_position.then_some(position),
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_initialize_notifications(
    db: *mut c_void,
    device: Bytes,
) -> Status {
    // SAFETY: the host owns the connection and device bytes for the call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.initialize_notifications(device.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_notifications(
    db: *mut c_void,
    device: Bytes,
    context: *mut c_void,
    read: Option<ReadNotification>,
) -> ReadResult {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host's context and device bytes are live throughout the
        // call. Each notification borrows its row only inside the callback.
        unsafe {
            Storage::borrow(db)?.notifications(device.borrow()?, |item| {
                let notification = Notification {
                    sequence: item.sequence,
                    conversation: Bytes::from_slice(item.conversation),
                    message: OptionalBytes::from_slice(item.message),
                    position: item.read_position.unwrap_or(0.0),
                    has_position: item.read_position.is_some(),
                };
                if read(context, notification) {
                    Ok(())
                } else {
                    Err(Error::Codec)
                }
            })
        }
    })();
    match result {
        Ok(page) => ReadResult {
            status: Status::result(Ok(())),
            page,
        },
        Err(error) => ReadResult {
            status: Status::result(Err(error)),
            page: NotificationPage {
                checkpoint: 0,
                reset: false,
            },
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_acknowledge_notifications(
    db: *mut c_void,
    device: Bytes,
    through: i64,
) -> Status {
    // SAFETY: the host owns the connection and device bytes for the call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.acknowledge_notifications(device.borrow()?, through)
    })())
}
