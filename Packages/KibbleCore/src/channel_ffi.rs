use crate::channel::{Control, Effect, Entry, Failure, Input, Phase, Plan, State, StreamIdentity};

#[repr(C)]
pub struct Snapshot {
    aid: i64,
    attempt: i64,
    phase: u8,
}

impl Snapshot {
    fn restore(&self) -> State {
        let phase = match self.phase {
            0 => Phase::Idle,
            1 => Phase::Registering,
            2 => Phase::Handshaking,
            3 => Phase::Listening,
            4 => Phase::Reopening,
            5 => Phase::Reconnecting,
            6 => Phase::Failed,
            _ => Phase::Closed,
        };
        State {
            phase,
            highest_processed_aid: self.aid,
            attempt: self.attempt,
        }
    }
}

#[repr(C)]
pub struct FailureFacts {
    status: i64,
    kind: u8,
}

impl FailureFacts {
    fn decode(&self) -> Failure {
        match self.kind {
            1 => Failure::HttpStatus(self.status),
            2 => Failure::ServerClosed,
            3 => Failure::ServerStopped,
            4 => Failure::NoSessionIdentifier,
            5 => Failure::MalformedChunk,
            7 => Failure::Offline,
            _ => Failure::Transport,
        }
    }

    fn encode(failure: Failure) -> Self {
        let (kind, status) = match failure {
            Failure::HttpStatus(status) => (1, status),
            Failure::ServerClosed => (2, 0),
            Failure::ServerStopped => (3, 0),
            Failure::NoSessionIdentifier => (4, 0),
            Failure::MalformedChunk => (5, 0),
            Failure::Transport => (6, 0),
            Failure::Offline => (7, 0),
        };
        Self { kind, status }
    }
}

#[repr(C)]
pub struct Command {
    failure: FailureFacts,
    tag: u8,
    identity: u8,
}

#[repr(C)]
pub struct WireEntry {
    aid: i64,
    control: u8,
}

#[repr(C)]
pub struct Decision {
    state: Snapshot,
    failure: FailureFacts,
    delivered: usize,
    effect: u8,
    reset_framing: u8,
}

fn result(state: State, plan: Plan) -> Decision {
    let (effect, failure) = match plan.effect {
        Effect::None => (0, None),
        Effect::Register => (1, None),
        Effect::Handshake => (2, None),
        Effect::InitialPing => (3, None),
        Effect::Reopen => (4, None),
        Effect::Reconnect { report_close } => (5, report_close.then_some(Failure::ServerClosed)),
        Effect::AwaitNetwork => (6, None),
        Effect::Terminate(failure) => (7, Some(failure)),
        Effect::Finish => (8, None),
    };
    Decision {
        state: Snapshot {
            aid: state.highest_processed_aid,
            attempt: state.attempt,
            phase: state.phase as u8,
        },
        failure: failure.map_or(FailureFacts { status: 0, kind: 0 }, FailureFacts::encode),
        effect,
        delivered: plan.delivered,
        reset_framing: u8::from(plan.reset_framing),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_channel_advance(snapshot: Snapshot, command: Command) -> Decision {
    let mut state = snapshot.restore();
    let input = match command.tag {
        0 => Input::Connect,
        1 => Input::Registered,
        2 => Input::StreamOpened {
            status: command.failure.status,
            identity: match command.identity {
                0 => StreamIdentity::MissingHeader,
                2 => StreamIdentity::SameSession,
                3 => StreamIdentity::NewSession,
                _ => StreamIdentity::InvalidHeader,
            },
        },
        3 => Input::BodyEnded,
        4 => Input::Failed(command.failure.decode()),
        5 => Input::Retry,
        6 => Input::Disconnect,
        _ => return result(state, Plan::default()),
    };
    let plan = state.advance(input);
    result(state, plan)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_channel_can_recover(failure: FailureFacts) -> u8 {
    u8::from(failure.decode().is_recoverable())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_channel_receive(
    snapshot: Snapshot,
    entries: *const WireEntry,
    count: usize,
) -> Decision {
    let mut state = snapshot.restore();
    if count == 0
        || entries.is_null()
        || !entries.is_aligned()
        || count > isize::MAX as usize / core::mem::size_of::<WireEntry>()
    {
        return result(state, Plan::default());
    }
    // SAFETY: the host retains a live aligned buffer for this call.
    let entries = unsafe { core::slice::from_raw_parts(entries, count) };
    let plan = state.receive(entries.iter().map(|entry| Entry {
        aid: entry.aid,
        control: match entry.control {
            1 => Control::Close,
            2 => Control::Stop,
            _ => Control::Data,
        },
    }));
    result(state, plan)
}
