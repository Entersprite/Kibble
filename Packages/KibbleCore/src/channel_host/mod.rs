//! Native Google Chat receive loop. The host drives its HTTP, credential,
//! clock and reachability ports using the actions returned here.

mod wire;

use crate::{
    channel::{Effect, Entry, Failure, Input, Phase, Plan, State, StreamIdentity},
    channel_request::{Forward, Metadata, Poll, Request},
};
use core::sync::atomic::{AtomicU64, Ordering};
use std::{string::String, vec::Vec};
use unicode_normalization::UnicodeNormalization;

pub use wire::Array;

/// Identifies one transport operation or retry wait. This includes requests
/// from different accounts, so a wrong or late completion is ignored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket(u64);

impl Ticket {
    fn issue() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("WebChannel ticket space exhausted"),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseMode {
    /// Read the registration response and absorb the rotated cookies.
    Registration,
    /// Read the stream head. Hold its body until `Action::Read`.
    OpenStream,
    /// The initial forward POST is complete as soon as its headers arrive.
    InitialPing,
}

/// The host binds these provider fields to its configured account endpoint,
/// browser headers, and current cookie jar. These fields can contain a SID.
pub struct HttpRequest {
    pub metadata: Metadata,
    pub query: String,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    fn new(request: Request<'_>) -> Self {
        let metadata = request.metadata();
        let mut query = Vec::new();
        request.write_query(|part| query.extend_from_slice(part));
        let body = metadata.post.then(|| {
            let mut body = Vec::new();
            request.write_body(|part| body.extend_from_slice(part));
            body
        });
        Self {
            metadata,
            query: String::from_utf8(query).expect("request writer emits ASCII"),
            body,
        }
    }
}

pub enum Action {
    Send {
        ticket: Ticket,
        response: ResponseMode,
        request: HttpRequest,
    },
    Read {
        stream: Ticket,
        resumed: bool,
    },
    Retry {
        ticket: Ticket,
        attempt: i64,
        failure: Failure,
        await_network: bool,
    },
    Terminated(Termination),
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Termination {
    Channel(Failure),
    DeliveryRejected,
}

#[derive(Default)]
pub struct Step {
    /// Cancel these operations before performing the new action. Cancellation
    /// is idempotent, including when a response has already ended.
    pub retire_stream: Option<Ticket>,
    pub retire_pending: Option<Ticket>,
    pub action: Option<Action>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Pending {
    Registration,
    InitialPing,
    Retry,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Stream {
    Opening { forward_offset: i64 },
    WaitingForPing,
    Reading,
}

struct Receive<'a> {
    arrays: Vec<Array<'a>>,
    commit: ReceivePlan,
}

struct ReceivePlan {
    consumed: usize,
    candidate: State,
    plan: Plan,
}

pub struct Channel {
    state: State,
    sid: Option<String>,
    rid: i64,
    forward_offset: i64,
    stream: Option<(Ticket, Stream)>,
    pending: Option<(Ticket, Pending)>,
    buffer: Vec<u8>,
    recovering: bool,
}

impl Channel {
    /// Supply the initial randomized request counter from the host.
    pub fn new(rid: i64) -> Self {
        Self {
            rid,
            state: State::default(),
            sid: None,
            forward_offset: 0,
            stream: None,
            pending: None,
            buffer: Vec::new(),
            recovering: false,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn connect(&mut self) -> Step {
        self.advance(Input::Connect, "")
    }

    /// Call after the registration response and its cookie rotation are handled.
    pub fn registered(&mut self, ticket: Ticket, cache_buster: &str) -> Step {
        if !self.take_pending(ticket, Pending::Registration) {
            return Step::default();
        }
        self.advance(Input::Registered, cache_buster)
    }

    /// HTTP status takes precedence over the optional initial response header.
    pub fn opened(&mut self, ticket: Ticket, status: i64, header: Option<&[u8]>) -> Step {
        let Some((current, Stream::Opening { forward_offset })) = self.stream else {
            return Step::default();
        };
        if current != ticket {
            return Step::default();
        }
        let sid = if status == 200 {
            header.and_then(wire::session)
        } else {
            None
        };
        let identity = match (&sid, header) {
            (Some(incoming), _) => {
                if self
                    .sid
                    .as_ref()
                    .is_some_and(|previous| previous.nfc().eq(incoming.nfc()))
                {
                    StreamIdentity::SameSession
                } else {
                    StreamIdentity::NewSession
                }
            }
            (None, Some(_)) => StreamIdentity::InvalidHeader,
            (None, None) => StreamIdentity::MissingHeader,
        };
        let plan = self.state.advance(Input::StreamOpened { status, identity });
        if self.state.phase == Phase::Listening {
            self.sid = sid.or_else(|| self.sid.take());
            if plan.effect == Effect::None {
                return self.read(ticket);
            }
            self.forward_offset = forward_offset;
            self.stream = Some((ticket, Stream::WaitingForPing));
        }
        let failure = (status != 200).then_some(Failure::HttpStatus(status));
        self.apply(plan, failure, "")
    }

    pub fn ping_accepted(&mut self, ticket: Ticket) -> Step {
        if !self.take_pending(ticket, Pending::InitialPing) {
            return Step::default();
        }
        match self.stream {
            Some((stream, Stream::WaitingForPing)) => self.read(stream),
            _ => Step::default(),
        }
    }

    /// Apply a read only to the active stream. The callback must commit the
    /// complete delivered prefix atomically before returning true. On false
    /// the driver retires the poll without advancing the acknowledgement.
    pub fn receive(
        &mut self,
        stream: Ticket,
        bytes: &[u8],
        deliver: impl FnOnce(&[Array<'_>]) -> bool,
    ) -> Step {
        let Receive { arrays, commit } = match self.begin_receive(stream, bytes) {
            Ok(Some(batch)) => batch,
            Ok(None) => return Step::default(),
            Err(failure) => return self.advance(Input::Failed(failure), ""),
        };
        let delivered = arrays.is_empty() || deliver(&arrays);
        drop(arrays);
        self.finish_receive(stream, commit, delivered)
    }

    /// The HTTP driver owns this channel for its entire run and drops it on
    /// cancellation, including when this future is holding an uncommitted prefix.
    #[cfg(feature = "provider-http")]
    pub(crate) async fn receive_with(
        &mut self,
        stream: Ticket,
        bytes: &[u8],
        deliver: impl for<'a> AsyncFnOnce(&'a [Array<'a>]) -> bool,
    ) -> Step {
        let Receive { arrays, commit } = match self.begin_receive(stream, bytes) {
            Ok(Some(batch)) => batch,
            Ok(None) => return Step::default(),
            Err(failure) => return self.advance(Input::Failed(failure), ""),
        };
        let delivered = arrays.is_empty() || deliver(&arrays).await;
        drop(arrays);
        self.finish_receive(stream, commit, delivered)
    }

    fn begin_receive(
        &mut self,
        stream: Ticket,
        bytes: &[u8],
    ) -> Result<Option<Receive<'_>>, Failure> {
        if !self.is_reading(stream) {
            return Ok(None);
        }
        wire::append(&mut self.buffer, bytes).map_err(|_| Failure::MalformedChunk)?;
        let (consumed, mut arrays) =
            wire::arrays(&self.buffer).map_err(|_| Failure::MalformedChunk)?;
        let mut candidate = self.state;
        let plan = candidate.receive(arrays.iter().map(|array| Entry {
            aid: array.aid,
            control: array.control,
        }));
        arrays.truncate(plan.delivered);
        Ok(Some(Receive {
            arrays,
            commit: ReceivePlan {
                consumed,
                candidate,
                plan,
            },
        }))
    }

    fn finish_receive(&mut self, stream: Ticket, commit: ReceivePlan, delivered: bool) -> Step {
        if !delivered {
            let mut step = self.disconnect();
            step.action = Some(Action::Terminated(Termination::DeliveryRejected));
            return step;
        }
        let ReceivePlan {
            consumed,
            candidate,
            plan,
        } = commit;
        self.state = candidate;
        if plan.effect == Effect::None {
            self.buffer.drain(..consumed);
            return self.read(stream);
        }
        self.apply(plan, Some(Failure::ServerClosed), "")
    }

    pub fn ended(&mut self, stream: Ticket, cache_buster: &str) -> Step {
        if !self.is_reading(stream) {
            return Step::default();
        }
        self.advance(Input::BodyEnded, cache_buster)
    }

    pub fn failed(&mut self, ticket: Ticket, offline: bool) -> Step {
        let current_stream = self.stream.is_some_and(|(active, _)| active == ticket);
        let current_request = self
            .pending
            .is_some_and(|(active, purpose)| active == ticket && purpose != Pending::Retry);
        if !current_stream && !current_request {
            return Step::default();
        }
        let failure = if offline {
            Failure::Offline
        } else {
            Failure::Transport
        };
        self.advance(Input::Failed(failure), "")
    }

    pub fn retry(&mut self, ticket: Ticket) -> Step {
        if !self.take_pending(ticket, Pending::Retry) {
            return Step::default();
        }
        self.advance(Input::Retry, "")
    }

    pub fn disconnect(&mut self) -> Step {
        self.advance(Input::Disconnect, "")
    }

    fn is_reading(&self, ticket: Ticket) -> bool {
        self.stream == Some((ticket, Stream::Reading))
    }

    fn read(&mut self, stream: Ticket) -> Step {
        self.stream = Some((stream, Stream::Reading));
        Step {
            action: Some(Action::Read {
                stream,
                resumed: core::mem::take(&mut self.recovering),
            }),
            ..Step::default()
        }
    }

    fn take_pending(&mut self, ticket: Ticket, expected: Pending) -> bool {
        if self.pending != Some((ticket, expected)) {
            return false;
        }
        self.pending = None;
        true
    }

    fn advance(&mut self, input: Input, cache_buster: &str) -> Step {
        let failure = if let Input::Failed(failure) = input {
            Some(failure)
        } else {
            None
        };
        let plan = self.state.advance(input);
        self.apply(plan, failure, cache_buster)
    }

    fn apply(&mut self, plan: Plan, failure: Option<Failure>, cache_buster: &str) -> Step {
        let mut step = Step::default();
        if plan.reset_framing {
            self.buffer = Vec::new();
            step.retire_stream = self.stream.take().map(|(ticket, _)| ticket);
            step.retire_pending = self.pending.take().map(|(ticket, _)| ticket);
        }
        if !matches!(self.state.phase, Phase::Listening | Phase::Reopening) {
            self.sid = None;
        }
        step.action = match plan.effect {
            Effect::None => None,
            Effect::Register => Some(self.start_registration()),
            Effect::Handshake => {
                self.rid = self.rid.wrapping_add(1);
                let request = HttpRequest::new(Request::Handshake {
                    rid: self.rid,
                    cache_buster,
                });
                Some(self.open_stream(request, 1))
            }
            Effect::InitialPing => Some(self.initial_ping()),
            Effect::Reopen => {
                let request = HttpRequest::new(Request::Reopen(Poll {
                    sid: self.sid.as_deref().expect("reopen requires an active SID"),
                    aid: self.state.highest_processed_aid,
                    cache_buster,
                }));
                Some(self.open_stream(request, 0))
            }
            Effect::Reconnect { .. } | Effect::AwaitNetwork => {
                self.recovering = true;
                let ticket = Ticket::issue();
                self.pending = Some((ticket, Pending::Retry));
                Some(Action::Retry {
                    ticket,
                    attempt: self.state.attempt,
                    failure: failure.expect("reconnect requires a cause"),
                    await_network: plan.effect == Effect::AwaitNetwork,
                })
            }
            Effect::Terminate(failure) => Some(Action::Terminated(Termination::Channel(failure))),
            Effect::Finish => Some(Action::Finished),
        };
        step
    }

    fn start_registration(&mut self) -> Action {
        let ticket = Ticket::issue();
        self.pending = Some((ticket, Pending::Registration));
        Action::Send {
            ticket,
            response: ResponseMode::Registration,
            request: HttpRequest::new(Request::Register),
        }
    }

    fn open_stream(&mut self, request: HttpRequest, forward_offset: i64) -> Action {
        let ticket = Ticket::issue();
        self.stream = Some((ticket, Stream::Opening { forward_offset }));
        Action::Send {
            ticket,
            response: ResponseMode::OpenStream,
            request,
        }
    }

    fn initial_ping(&mut self) -> Action {
        let request = HttpRequest::new(Request::Ping {
            forward: self.next_forward(),
            active: true,
        });
        let ticket = Ticket::issue();
        self.pending = Some((ticket, Pending::InitialPing));
        Action::Send {
            ticket,
            response: ResponseMode::InitialPing,
            request,
        }
    }

    /// A transient forward request uses the current SID, including while
    /// the server is opening another poll for that same session.
    pub fn activity(&mut self, active: bool) -> Option<(Ticket, HttpRequest)> {
        let stream = self.forward_stream()?;
        let request = Request::Ping {
            forward: self.next_forward(),
            active,
        };
        Some((stream, HttpRequest::new(request)))
    }

    /// Uses the current SID and the same counters as the initial ping.
    pub fn subscribe(&mut self, event_json: &str) -> Option<(Ticket, HttpRequest)> {
        let stream = self.forward_stream()?;
        let request = Request::Subscribe {
            forward: self.next_forward(),
            event_json,
        };
        Some((stream, HttpRequest::new(request)))
    }

    fn forward_stream(&self) -> Option<Ticket> {
        let (ticket, stream) = self.stream?;
        match stream {
            Stream::Reading => Some(ticket),
            Stream::Opening { .. } if self.state.phase == Phase::Reopening => Some(ticket),
            _ => None,
        }
    }

    fn next_forward(&mut self) -> Forward<'_> {
        self.rid = self.rid.wrapping_add(1);
        let offset = self.forward_offset;
        self.forward_offset = self.forward_offset.wrapping_add(1);
        Forward {
            sid: self
                .sid
                .as_deref()
                .expect("the forward channel requires a SID"),
            aid: self.state.highest_processed_aid,
            rid: self.rid,
            offset,
        }
    }
}
