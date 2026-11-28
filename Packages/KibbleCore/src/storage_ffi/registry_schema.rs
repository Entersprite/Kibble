use super::{Bytes, Error, OptionalTime, Status, Storage, c_void};
use crate::storage::{LegacyLinkCodec, LegacyLinkFields};

#[repr(C)]
pub struct Fields {
    phase: Bytes,
    birth: OptionalTime,
    valid: bool,
}

type InspectLink = unsafe extern "C" fn(*mut c_void, Bytes) -> Fields;

struct LinkCodec {
    context: *mut c_void,
    inspect: InspectLink,
    fields: Option<Fields>,
}

impl LegacyLinkCodec for LinkCodec {
    fn inspect(&mut self, record: &[u8]) -> Result<LegacyLinkFields<'_>, Error> {
        // SAFETY: the host keeps the context and returned buffer live until the next call.
        let fields = unsafe { (self.inspect)(self.context, Bytes::from_slice(record)) };
        let fields = self.fields.insert(fields);
        if !fields.valid {
            return Err(Error::Codec);
        }
        Ok(LegacyLinkFields {
            // SAFETY: the host callback owns the buffer for this borrow.
            phase: unsafe { fields.phase.borrow() }?,
            born_at: fields.birth.get(),
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_initialize_registry(
    db: *mut c_void,
    context: *mut c_void,
    inspect: Option<InspectLink>,
) -> Status {
    let result = (|| {
        let mut codec = LinkCodec {
            context,
            inspect: inspect.ok_or(Error::Codec)?,
            fields: None,
        };
        // SAFETY: caller owns the connection and retains the callback context.
        unsafe { Storage::borrow(db)?.initialize_registry(&mut codec) }
    })();
    Status::result(result)
}
