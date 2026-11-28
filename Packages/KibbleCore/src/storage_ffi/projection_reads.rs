use super::{Bytes, Error, OptionalBytes, OptionalTime, Read, Status, Storage, read_value};
use crate::storage::{CallBefore, ProjectionBindings, ProjectionQuery};
use core::{
    ffi::{c_char, c_void},
    ptr,
};

#[repr(C)]
pub struct Query {
    kind: u32,
    id: OptionalBytes,
    limit: i64,
}

#[repr(C)]
pub struct Plan {
    sql: *const c_char,
    limit: i64,
}

impl Plan {
    fn new(query: ProjectionQuery<'_>) -> Self {
        let Ok((sql, bindings)) = query.plan() else {
            return Self::invalid();
        };
        Self {
            sql: sql.as_ptr(),
            limit: match bindings {
                ProjectionBindings::History(_, limit) | ProjectionBindings::Calls(_, _, limit) => {
                    limit
                }
                _ => 0,
            },
        }
    }

    fn invalid() -> Self {
        Self {
            sql: ptr::null(),
            limit: 0,
        }
    }
}

/// Swift can decode a statement directly through GRDB's typed cursor. The
/// binding order and selected rows are the same as for a native Rust host.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_projection_plan(input: Query) -> Plan {
    // SAFETY: the query borrows the host's input for this call only.
    let query = match (input.kind, unsafe { input.id.borrow() }) {
        (0, Ok(None)) => ProjectionQuery::Conversations,
        (1, Ok(Some(id))) => ProjectionQuery::Conversation(id),
        (2, Ok(id)) => ProjectionQuery::Membership(id),
        (3, Ok(Some(id))) => ProjectionQuery::Message(id),
        (4, Ok(Some(id))) => ProjectionQuery::MessageLocation(id),
        (5, Ok(Some(conversation))) => ProjectionQuery::RecentHistory {
            conversation,
            limit: input.limit,
        },
        (6, Ok(None)) => ProjectionQuery::Members,
        (7, Ok(None)) => ProjectionQuery::NotificationMembers(&[]),
        (8, Ok(None)) => ProjectionQuery::LocalMember,
        (9, Ok(None)) => ProjectionQuery::ConnectionState,
        (10, Ok(None)) => ProjectionQuery::ResourceStatuses,
        (11, Ok(Some(id))) => ProjectionQuery::Pins(id),
        _ => return Plan::invalid(),
    };
    Plan::new(query)
}

#[repr(C)]
pub struct CallHistory {
    conversation: OptionalBytes,
    before: OptionalBytes,
    before_time: f64,
    limit: i64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_call_history_plan(input: CallHistory) -> Plan {
    // SAFETY: the host keeps both optional IDs live for the duration of the call.
    let (Ok(conversation), Ok(before)) = (unsafe { input.conversation.borrow() }, unsafe {
        input.before.borrow()
    }) else {
        return Plan::invalid();
    };
    Plan::new(ProjectionQuery::CallHistory {
        conversation,
        before: before.map(|message| CallBefore {
            time: input.before_time,
            message,
        }),
        limit: input.limit,
    })
}

#[repr(C)]
pub struct ThreadSummary {
    status: Status,
    has_thread: bool,
    reply_count: i64,
    last_activity: OptionalTime,
    read_position: OptionalTime,
    marked_unread_at: OptionalTime,
    unread_count: i64,
    has_unread_count: bool,
    followed: bool,
    unread: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_storage_notification_thread(
    db: *mut c_void,
    conversation: Bytes,
    thread: Bytes,
    context: *mut c_void,
    read: Option<Read>,
) -> ThreadSummary {
    let result = (|| {
        let read = read.ok_or(Error::Codec)?;
        // SAFETY: the host keeps the SQLite connection, IDs and callback context live.
        unsafe {
            Storage::borrow(db)?.notification_thread(
                conversation.borrow()?,
                thread.borrow()?,
                |id| read_value(context, read, id),
            )
        }
    })();
    let summary = result.unwrap_or_default();
    let thread = summary.unwrap_or_default();
    ThreadSummary {
        status: Status::result(result.map(|_| ())),
        has_thread: summary.is_some(),
        reply_count: thread.reply_count,
        last_activity: optional_time(thread.last_activity),
        read_position: optional_time(thread.read_position),
        marked_unread_at: optional_time(thread.marked_unread_at),
        unread_count: thread.unread_count.unwrap_or_default(),
        has_unread_count: thread.unread_count.is_some(),
        followed: thread.followed,
        unread: thread.unread,
    }
}

fn optional_time(value: Option<f64>) -> OptionalTime {
    OptionalTime {
        value: value.unwrap_or_default(),
        present: value.is_some(),
    }
}
