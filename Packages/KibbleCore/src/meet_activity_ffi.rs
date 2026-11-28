//! Bounded Meet observations borrowed from the current provider payload.

use crate::{
    meet_data::{Error, activities, utf8},
    meet_data_ffi::{Append, OptionalNumber, Slice, code},
};
use core::ffi::c_void;

fn text(value: Option<&str>) -> Slice {
    value.map_or_else(Slice::missing, Slice::text)
}

#[repr(C)]
pub struct Collection {
    field: u64,
    version: u64,
    value: Slice,
    global_name: Slice,
    kind: u8,
}

type VisitCollection = unsafe extern "C" fn(*mut c_void, *const Collection);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_sync(
    space: Slice,
    output: *mut c_void,
    append: Option<Append>,
) {
    // SAFETY: the argument and emitted chunks are lent for this synchronous call.
    let (Some(space), Some(append)) = ((unsafe { space.view() }).and_then(utf8), append) else {
        return;
    };
    activities::sync(space, |bytes| {
        // SAFETY: the chunk remains live through the callback.
        unsafe { append(output, bytes.as_ptr(), bytes.len()) };
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_snapshot(
    input: Slice,
    space: Slice,
    isolate: bool,
    output: *mut c_void,
    visit: Option<VisitCollection>,
) -> u8 {
    // SAFETY: the entry point borrows both inputs and emits synchronous views.
    let (Some(input), Some(space), Some(visit)) = (
        unsafe { input.view() },
        (unsafe { space.view() }).and_then(utf8),
        visit,
    ) else {
        return code(Err(Error::Malformed));
    };
    code(activities::snapshot(input, space, isolate, |event| {
        use activities::Observation;
        let row = match event {
            Observation::Full { field, version } => Collection {
                field,
                version,
                value: Slice::missing(),
                global_name: Slice::missing(),
                kind: 0,
            },
            Observation::Row {
                field,
                value,
                global_name,
            } => Collection {
                field,
                version: 0,
                value: Slice::bytes(value),
                global_name: text(global_name),
                kind: 1,
            },
            Observation::Unavailable { field } => Collection {
                field,
                version: 0,
                value: Slice::missing(),
                global_name: Slice::missing(),
                kind: 2,
            },
        };
        // SAFETY: the row and borrowed slices stay live while the callback consumes them.
        unsafe { visit(output, &row) };
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_global(name: Slice, field: u64) -> bool {
    // SAFETY: the caller borrows the name for the duration of the call.
    (unsafe { name.view() })
        .and_then(utf8)
        .is_some_and(|name| activities::global_resource(name, field))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_room_name(name: Slice, space: Slice) -> bool {
    // SAFETY: these UTF-8 inputs are borrowed synchronously.
    (unsafe { name.view() })
        .and_then(utf8)
        .zip((unsafe { space.view() }).and_then(utf8))
        .is_some_and(|(name, space)| activities::breakout_resource(name, space))
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_meet_activity_accepts_version(current: u64, observed: u64) -> bool {
    activities::accepts_version(Some(current), observed)
}

#[repr(C)]
pub struct Series {
    name: Slice,
    accepting: bool,
    anonymous: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_series(input: Slice) -> Series {
    // SAFETY: the returned name borrows the supplied row until the platform copies it.
    let series = activities::series((unsafe { input.view() }).unwrap_or(b""));
    Series {
        name: text(series.name),
        accepting: series.accepting,
        anonymous: series.anonymous,
    }
}

#[repr(C)]
pub struct Artifact {
    session: Slice,
    language: Slice,
    kind: u8,
    phase: u8,
    issue: u8,
}

#[repr(C)]
pub struct SpaceSettings {
    present: bool,
    attendance: bool,
    chat_locked: bool,
}

type VisitArtifact = unsafe extern "C" fn(*mut c_void, *const Artifact);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_space(
    input: Slice,
    output: *mut c_void,
    visit: Option<VisitArtifact>,
) -> SpaceSettings {
    // SAFETY: the caller borrows the payload and consumes emitted artifact rows synchronously.
    let settings = (unsafe { input.view() })
        .zip(visit)
        .and_then(|(data, visit)| {
            activities::visit_space(data, |row| {
                let row = Artifact {
                    session: text(row.session),
                    language: text(row.language),
                    kind: row.kind,
                    phase: row.phase as u8,
                    issue: row.issue as u8,
                };
                // SAFETY: the artifact and its views are valid through the callback.
                unsafe { visit(output, &row) };
            })
        });
    let (attendance, chat_locked) = settings.unwrap_or_default();
    SpaceSettings {
        present: settings.is_some(),
        attendance,
        chat_locked,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_recording_language(input: Slice) -> Slice {
    // SAFETY: the result borrows the input until the host copies the language.
    text((unsafe { input.view() }).and_then(activities::recording_language))
}

#[repr(C)]
pub struct Poll {
    name: Slice,
    question: Slice,
    open: bool,
    visible: OptionalNumber,
}

type VisitOption = unsafe extern "C" fn(*mut c_void, Slice, u64, bool);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_poll(
    input: Slice,
    parent: Slice,
    output: *mut c_void,
    visit: Option<VisitOption>,
) -> Poll {
    // SAFETY: both inputs remain live throughout this function and the result copy.
    let poll = (unsafe { input.view() })
        .zip((unsafe { parent.view() }).and_then(utf8))
        .and_then(|(row, parent)| activities::poll(row, parent));
    let (Some(poll), Some(visit)) = (poll, visit) else {
        return Poll {
            name: Slice::missing(),
            question: Slice::missing(),
            open: false,
            visible: None.into(),
        };
    };
    for option in poll.options() {
        // SAFETY: the label is borrowed during the callback only.
        unsafe {
            visit(
                output,
                Slice::text(option.label),
                option.votes,
                option.selected,
            )
        };
    }
    Poll {
        name: Slice::text(poll.name),
        question: Slice::text(poll.question),
        open: poll.open,
        visible: poll.visible.map(u64::from).into(),
    }
}

#[repr(C)]
pub struct Question {
    name: Slice,
    text: Slice,
    votes: u64,
    voted: bool,
    answered: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_question(input: Slice, parent: Slice) -> Question {
    // SAFETY: the returned strings borrow the input until the caller copies them.
    let row = (unsafe { input.view() })
        .zip((unsafe { parent.view() }).and_then(utf8))
        .and_then(|(row, parent)| activities::question(row, parent));
    match row {
        Some(row) => Question {
            name: Slice::text(row.name),
            text: Slice::text(row.text),
            votes: row.votes,
            voted: row.voted,
            answered: row.answered,
        },
        None => Question {
            name: Slice::missing(),
            text: Slice::missing(),
            votes: 0,
            voted: false,
            answered: false,
        },
    }
}

#[repr(C)]
pub struct Person {
    name: Slice,
    title: Slice,
    assigned_room: Slice,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_person(input: Slice) -> Person {
    // SAFETY: the returned fields borrow the current input.
    match (unsafe { input.view() }).and_then(activities::person) {
        Some(row) => Person {
            name: Slice::text(row.name),
            title: text(row.title),
            assigned_room: text(row.assigned_room),
        },
        None => Person {
            name: Slice::missing(),
            title: Slice::missing(),
            assigned_room: Slice::missing(),
        },
    }
}

#[repr(C)]
pub struct Room {
    name: Slice,
    title: Slice,
    code: Slice,
    open: bool,
}

type VisitRoom = unsafe extern "C" fn(*mut c_void, *const Room);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_rooms(
    input: Slice,
    output: *mut c_void,
    visit: Option<VisitRoom>,
) -> u64 {
    // SAFETY: the response and visited records remain live through the calls below.
    let (Some(input), Some(visit)) = (unsafe { input.view() }, visit) else {
        return 0;
    };
    activities::visit_rooms(input, |row| {
        let row = Room {
            name: Slice::text(row.name),
            title: Slice::text(row.title),
            code: text(row.code),
            open: row.open,
        };
        // SAFETY: the record and its string views are consumed synchronously.
        unsafe { visit(output, &row) };
    })
}

#[repr(C)]
pub struct MeetingMessage {
    name: Slice,
    text: Slice,
    device: Slice,
    seconds: OptionalNumber,
    nanos: u64,
    pinned: OptionalNumber,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_public_message(input: Slice) -> MeetingMessage {
    // SAFETY: string results borrow the message until the enclosing host call copies them.
    match (unsafe { input.view() }).and_then(activities::public_message) {
        Some(row) => MeetingMessage {
            name: Slice::text(row.name),
            text: Slice::text(row.text),
            device: text(row.device),
            seconds: row.timestamp.map(|(seconds, _)| seconds).into(),
            nanos: row.timestamp.map_or(0, |(_, nanos)| nanos),
            pinned: row.pinned.map(u64::from).into(),
        },
        None => MeetingMessage {
            name: Slice::missing(),
            text: Slice::missing(),
            device: Slice::missing(),
            seconds: None.into(),
            nanos: 0,
            pinned: None.into(),
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_collection_version(input: Slice) -> OptionalNumber {
    // SAFETY: the caller lends the full collection for the duration of this read.
    (unsafe { input.view() })
        .and_then(|input| activities::version(input, false).ok())
        .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_activity_confirm(
    rule: u8,
    expectation: Slice,
    report: Slice,
) -> bool {
    // SAFETY: the caller lends both records for the synchronous comparison.
    let (Some(rule), Some(expectation), Some(report)) = (
        activities::Rule::from_code(rule),
        unsafe { expectation.view() },
        unsafe { report.view() },
    ) else {
        return false;
    };
    activities::confirms(rule, expectation, report)
}
