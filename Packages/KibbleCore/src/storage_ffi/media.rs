use super::{Bytes, Error, OptionalBytes, Read, Status, Storage, borrow_array, read_value};
use crate::storage::{MediaCandidate, MediaFacts, MediaOrigin, MediaTable, MediaVisibility};
use core::{
    ffi::{c_char, c_void},
    ptr,
};

#[repr(C)]
pub struct Origin {
    kind: u32,
    id: Bytes,
    conversation: Bytes,
}

impl Origin {
    unsafe fn borrow(&self) -> Result<MediaOrigin<'_>, Error> {
        // SAFETY: Swift keeps these identifier buffers live for the call.
        unsafe {
            Ok(match self.kind {
                0 => MediaOrigin::Message {
                    conversation: self.conversation.borrow()?,
                    id: self.id.borrow()?,
                },
                1 => MediaOrigin::PinnedMessage {
                    conversation: self.conversation.borrow()?,
                    id: self.id.borrow()?,
                },
                2 => MediaOrigin::Member(self.id.borrow()?),
                3 => MediaOrigin::Conversation(self.id.borrow()?),
                _ => return Err(Error::Invalid),
            })
        }
    }
}

#[repr(C)]
pub struct Facts {
    origin: Origin,
    canonical: bool,
    created_at: f64,
    expiry: f64,
    touched_at: f64,
}

#[repr(C)]
pub struct Candidate {
    key: Bytes,
    value: Bytes,
    new_version: Bytes,
    remote_image_scheme: OptionalBytes,
}

#[repr(C)]
pub struct Boolean {
    status: Status,
    value: bool,
}

impl Boolean {
    fn from_result(result: Result<bool, Error>) -> Self {
        Self {
            status: Status::result(result.map(|_| ())),
            value: result.unwrap_or_default(),
        }
    }
}

fn table(kind: u32) -> Result<MediaTable, Error> {
    match kind {
        0 => Ok(MediaTable::Message),
        1 => Ok(MediaTable::Member),
        2 => Ok(MediaTable::Conversation),
        _ => Err(Error::Invalid),
    }
}

/// Selects a fixed query for the host's typed SQLite decoder.
#[unsafe(no_mangle)]
pub extern "C" fn kibble_storage_media_sql(kind: u32, mode: u32) -> *const c_char {
    match (mode, table(kind)) {
        (0, Ok(table)) => table.row_sql().as_ptr(),
        (1, Ok(table)) => table.ids_sql().as_ptr(),
        (2, _) => MediaVisibility::Sources.sql().as_ptr(),
        _ => ptr::null(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_replace_media(
    db: *mut c_void,
    facts: Facts,
    candidates: *const Candidate,
    count: usize,
) -> Status {
    // SAFETY: the host owns the serialized connection and candidate buffers.
    Status::result((|| unsafe {
        let candidates = borrow_array(candidates, count)?.iter().map(|candidate| {
            Ok(MediaCandidate {
                key: candidate.key.borrow()?,
                value: candidate.value.borrow()?,
                new_version: candidate.new_version.borrow()?,
                remote_image_scheme: candidate.remote_image_scheme.borrow()?,
            })
        });
        Storage::borrow(db)?.replace_media_sources(
            &MediaFacts {
                origin: facts.origin.borrow()?,
                canonical: facts.canonical,
                created_at: facts.created_at,
                expiry: facts.expiry,
                touched_at: facts.touched_at,
            },
            candidates,
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_current_media(
    db: *mut c_void,
    key: Bytes,
    origin: Origin,
    version: Bytes,
    now: f64,
) -> Boolean {
    // SAFETY: the host owns the serialized connection and input buffers.
    Boolean::from_result((|| unsafe {
        Storage::borrow(db)?.is_current_media_source(
            key.borrow()?,
            &origin.borrow()?,
            version.borrow()?,
            now,
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_has_media_origin(
    db: *mut c_void,
    kind: u32,
    id: Bytes,
) -> Boolean {
    // SAFETY: the host owns the serialized connection and identifier.
    Boolean::from_result((|| unsafe {
        Storage::borrow(db)?.has_media_origin(table(kind)?, id.borrow()?)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_remove_message_media(
    db: *mut c_void,
    id: Bytes,
    pinned: bool,
) -> Status {
    // SAFETY: the host owns the serialized connection and identifier buffers.
    Status::result((|| unsafe {
        Storage::borrow(db)?.remove_message_media(id.borrow()?, pinned)
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_purge_media(
    db: *mut c_void,
    operation: u32,
    conversation: Bytes,
    ids: *const Bytes,
    count: usize,
) -> Status {
    // SAFETY: the host owns the connection, identifier and array for this call.
    Status::result((|| unsafe {
        let mut store = Storage::borrow(db)?;
        let ids = borrow_array(ids, count)?.iter().map(|id| id.borrow());
        match operation {
            0 => store.prune_orphan_media(),
            1 => store.clear_message_media(),
            2 => store.clear_message_media_for(ids),
            3 => store.remove_conversation_media(conversation.borrow()?),
            4 => store.retain_pin_media(conversation.borrow()?, ids),
            5 => store.trim_media_catalog(),
            _ => Err(Error::Invalid),
        }
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_remember_upload(
    db: *mut c_void,
    id: Bytes,
    conversation: Bytes,
    value: Bytes,
    now: f64,
    expiry: f64,
) -> Status {
    // SAFETY: the host owns the connection and input buffers for this call.
    Status::result((|| unsafe {
        Storage::borrow(db)?.remember_upload(
            id.borrow()?,
            conversation.borrow()?,
            value.borrow()?,
            now,
            expiry,
        )
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_uploaded_attachment(
    db: *mut c_void,
    id: Bytes,
    conversation: Bytes,
    now: f64,
    context: *mut c_void,
    read: Option<Read>,
) -> Status {
    Status::result((|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host owns the connection, input buffers and callback context.
        unsafe {
            Storage::borrow(db)?.uploaded_attachment(
                id.borrow()?,
                conversation.borrow()?,
                now,
                |value| read_value(context, read, value),
            )
        }
    })())
}
