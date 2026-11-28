//! Synchronous borrowed views for the platform data-channel adapters.

use crate::meet_data::{Error, caption, chat, utf8};
use core::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Slice {
    data: *const u8,
    len: usize,
}

impl Slice {
    pub(super) fn bytes(value: &[u8]) -> Self {
        Self {
            data: value.as_ptr(),
            len: value.len(),
        }
    }

    pub(super) fn text(value: &str) -> Self {
        Self::bytes(value.as_bytes())
    }

    pub(super) fn missing() -> Self {
        Self {
            data: core::ptr::null(),
            len: 0,
        }
    }

    pub(super) unsafe fn view<'a>(self) -> Option<&'a [u8]> {
        if self.len == 0 {
            return Some(&[]);
        }
        if self.data.is_null() || self.len > isize::MAX as usize {
            return None;
        }
        // SAFETY: the C caller borrows its initialized input for this call.
        Some(unsafe { core::slice::from_raw_parts(self.data, self.len) })
    }
}

pub(super) type Append = unsafe extern "C" fn(*mut c_void, *const u8, usize);
type VisitReaction = unsafe extern "C" fn(*mut c_void, Slice, Slice, Slice);
type VisitCaption = unsafe extern "C" fn(*mut c_void, *const CaptionUpdate);
type VisitLanguage = unsafe extern "C" fn(*mut c_void, Slice, Slice);

pub(super) fn code(result: Result<(), Error>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(Error::Malformed) => 1,
        Err(Error::InvalidIdentifier) => 2,
        Err(Error::Rejected) => 3,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_write_frame(
    kind: u8,
    sequence: u64,
    option: bool,
    first: Slice,
    second: Slice,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    let Some(append) = append else {
        return code(Err(Error::InvalidIdentifier));
    };
    // SAFETY: the caller borrows both string arguments and consumes emitted bytes.
    let strings = unsafe { first.view().zip(second.view()) };
    let Some((first, second)) = strings.and_then(|(first, second)| utf8(first).zip(utf8(second)))
    else {
        return code(Err(Error::InvalidIdentifier));
    };
    let write = |part: &[u8]| {
        // SAFETY: each borrowed segment is valid during the callback.
        unsafe { append(context, part.as_ptr(), part.len()) };
    };
    code(match kind {
        0 => chat::react(first, sequence, write),
        1 => chat::send(first, sequence, recipient(option), write),
        2 => chat::set_pin(first, option, sequence, write),
        3 => caption::subscribe(sequence, write),
        4 => caption::configure(first, second, option, sequence, write),
        5 => caption::disable(sequence, write),
        _ => Err(Error::InvalidIdentifier),
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_reactions(
    input: Slice,
    context: *mut c_void,
    visit: Option<VisitReaction>,
) -> u8 {
    // SAFETY: input and synchronous callback context are lent by the C caller.
    let (Some(data), Some(visit)) = (unsafe { input.view() }, visit) else {
        return 1;
    };
    code(chat::reactions(data, |row| {
        // SAFETY: strings remain borrowed until this callback returns.
        unsafe {
            visit(
                context,
                Slice::text(row.emoji),
                Slice::text(row.device),
                Slice::text(row.display_name),
            );
        }
    }))
}

#[derive(Default)]
#[repr(C)]
pub struct OptionalNumber {
    value: u64,
    present: bool,
}

impl From<Option<u64>> for OptionalNumber {
    fn from(value: Option<u64>) -> Self {
        Self {
            value: value.unwrap_or_default(),
            present: value.is_some(),
        }
    }
}

#[repr(C)]
pub struct ChatReply {
    provider_status: u64,
    status: u8,
    create_type: OptionalNumber,
    create_recipient: OptionalNumber,
    create_revision: OptionalNumber,
    matched: bool,
    has_create: bool,
    create_start: usize,
    create_len: usize,
}

impl ChatReply {
    fn unreadable() -> Self {
        Self {
            provider_status: 0,
            status: 1,
            create_type: OptionalNumber::default(),
            create_recipient: OptionalNumber::default(),
            create_revision: OptionalNumber::default(),
            matched: false,
            has_create: false,
            create_start: 0,
            create_len: 0,
        }
    }
    fn read(data: &[u8], sequence: u64, waiting_room: bool) -> Self {
        let Ok(reply) = chat::Reply::read(data, sequence) else {
            return Self::unreadable();
        };
        let raw = reply.create_message().ok();
        let created = reply.confirmed_create(recipient(waiting_room));
        let (create_start, create_len) = created.as_ref().map_or((0, 0), |message| {
            (
                message.as_ptr() as usize - data.as_ptr() as usize,
                message.len(),
            )
        });
        Self {
            provider_status: reply.status,
            status: code(created.map(|_| ())),
            create_type: raw.and_then(chat::message_type).into(),
            create_recipient: raw.and_then(chat::message_recipient).into(),
            create_revision: reply.create_revision().into(),
            matched: true,
            has_create: raw.is_some(),
            create_start,
            create_len,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_chat_matches(input: Slice, sequence: u64) -> bool {
    // SAFETY: the caller lends the input bytes for this call.
    (unsafe { input.view() }).is_some_and(|data| chat::Reply::read(data, sequence).is_ok())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_chat_read(
    input: Slice,
    sequence: u64,
    waiting_room: bool,
) -> ChatReply {
    // SAFETY: the caller lends the input bytes for this call.
    (unsafe { input.view() }).map_or_else(ChatReply::unreadable, |data| {
        ChatReply::read(data, sequence, waiting_room)
    })
}

#[repr(C)]
pub struct PinReply {
    revision: OptionalNumber,
    status: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_chat_pin(
    input: Slice,
    sequence: u64,
    name: Slice,
    pinned: bool,
) -> PinReply {
    // SAFETY: input and name are borrowed for the call.
    let read = (unsafe { input.view().zip(name.view()) }).and_then(|(data, name)| {
        Some(
            chat::Reply::read(data, sequence)
                .ok()?
                .pin_revision(utf8(name)?, pinned),
        )
    });
    let result = read.unwrap_or(Err(Error::Malformed));
    PinReply {
        revision: result.ok().flatten().into(),
        status: code(result.map(|_| ())),
    }
}

#[repr(C)]
pub struct MessageFacts {
    public_text: bool,
    waiting_text: bool,
    pin: OptionalNumber,
    seconds: OptionalNumber,
    nanos: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_message_facts(input: Slice) -> MessageFacts {
    // SAFETY: caller borrows the message buffer only for this call.
    let data = unsafe { input.view() }.unwrap_or_default();
    let timestamp = chat::timestamp(data);
    MessageFacts {
        public_text: chat::public_text(data),
        waiting_text: chat::waiting_text(data),
        pin: chat::public_pin(data).map(u64::from).into(),
        seconds: timestamp.map(|(seconds, _)| seconds).into(),
        nanos: timestamp.map_or(0, |(_, nanos)| nanos),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_caption_status(
    input: Slice,
    subscribe: bool,
    sequence: u64,
) -> OptionalNumber {
    // SAFETY: caller borrows the reply for this call only.
    let data = unsafe { input.view() };
    let command = if subscribe {
        caption::Command::Subscribe
    } else {
        caption::Command::Configure
    };
    data.and_then(|data| caption::status(data, command, sequence).ok())
        .into()
}

#[repr(C)]
pub struct CaptionUpdate {
    resource: caption::Resource,
    text: Slice,
    speaker: Slice,
    display_language: Slice,
    spoken_language: Slice,
    speaker_number: i32,
    is_final: bool,
    kind: u8,
}

impl CaptionUpdate {
    fn change(kind: u8, resource: caption::Resource) -> Self {
        Self {
            resource,
            text: Slice::missing(),
            speaker: Slice::missing(),
            display_language: Slice::missing(),
            spoken_language: Slice::missing(),
            speaker_number: 0,
            is_final: false,
            kind,
        }
    }
    fn caption(value: caption::Caption<'_>) -> Self {
        let string = |value: Option<&str>| value.map_or_else(Slice::missing, Slice::text);
        Self {
            resource: value.resource,
            text: Slice::text(value.text),
            speaker: string(value.speaker),
            display_language: string(value.display_language),
            spoken_language: string(value.spoken_language),
            speaker_number: value.speaker_number,
            is_final: value.is_final,
            kind: 0,
        }
    }
    fn settings(version: u64, data: &[u8]) -> Self {
        let mut update = Self::change(2, caption::Resource { id: 0, version });
        update.text = Slice::bytes(data);
        update
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_caption_updates(
    input: Slice,
    context: *mut c_void,
    visit: Option<VisitCaption>,
) -> u8 {
    // SAFETY: caller lends the frame and consumes each update during the callback.
    let (Some(data), Some(visit)) = (unsafe { input.view() }, visit) else {
        return 1;
    };
    code(caption::updates(data, |update| {
        let update = match update {
            caption::Update::Caption(value) => CaptionUpdate::caption(value),
            caption::Update::Deletion(resource) => CaptionUpdate::change(1, resource),
            caption::Update::Settings { version, value } => CaptionUpdate::settings(version, value),
        };
        // SAFETY: update and the slices it references are live through this callback.
        unsafe { visit(context, &update) };
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_caption_languages(
    input: Slice,
    live: u64,
    alternate: u64,
    pairs: u64,
    context: *mut c_void,
    visit: Option<VisitLanguage>,
) -> OptionalNumber {
    // SAFETY: caller lends the frame and consumes each language synchronously.
    let (Some(data), Some(visit)) = (unsafe { input.view() }, visit) else {
        return None.into();
    };
    caption::languages(data, live, alternate, pairs, |language| {
        let (spoken, display) = match language {
            caption::Language::Live(tag) => (Slice::missing(), Slice::text(tag)),
            caption::Language::Translation { spoken, display } => {
                (Slice::text(spoken), Slice::text(display))
            }
        };
        // SAFETY: each language is a view of the live input.
        unsafe { visit(context, spoken, display) };
    })
    .ok()
    .map(u64::from)
    .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_language_valid(input: Slice) -> bool {
    // SAFETY: the caller lends the tag for this call only.
    (unsafe { input.view() })
        .and_then(utf8)
        .is_some_and(caption::language)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_caption_acknowledge(
    resources: *const caption::Resource,
    count: usize,
    context: *mut c_void,
    append: Option<Append>,
) {
    let Some(append) = append else { return };
    if count == 0 || resources.is_null() {
        return;
    }
    // SAFETY: the caller borrows an initialized, aligned resource array. Only its first 128 are read.
    let resources = unsafe { core::slice::from_raw_parts(resources, count.min(128)) };
    caption::acknowledge(resources, |part| {
        // SAFETY: emitted bytes remain valid during the callback.
        unsafe { append(context, part.as_ptr(), part.len()) };
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_caption_acknowledge_settings(
    versions: *const u64,
    count: usize,
    context: *mut c_void,
    append: Option<Append>,
) {
    let Some(append) = append else { return };
    if count == 0 || versions.is_null() {
        return;
    }
    // SAFETY: the caller borrows an initialized, aligned version array. Only its first 128 are read.
    let versions = unsafe { core::slice::from_raw_parts(versions, count.min(128)) };
    caption::acknowledge_settings(versions, |part| {
        // SAFETY: emitted bytes remain valid during the callback.
        unsafe { append(context, part.as_ptr(), part.len()) };
    });
}

fn recipient(waiting_room: bool) -> chat::Recipient {
    if waiting_room {
        chat::Recipient::WaitingRoom
    } else {
        chat::Recipient::Everyone
    }
}
