//! Google Chat WebChannel lifecycle and delivery decisions. A host owns the
//! transport, typed payloads and the stream's framing buffer.

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Phase {
    #[default]
    Idle,
    Registering,
    Handshaking,
    Listening,
    Reopening,
    Reconnecting,
    Failed,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    HttpStatus(i64),
    ServerClosed,
    ServerStopped,
    NoSessionIdentifier,
    MalformedChunk,
    Transport,
    Offline,
}

impl Failure {
    pub fn is_recoverable(self) -> bool {
        matches!(
            self,
            Self::ServerClosed
                | Self::Transport
                | Self::Offline
                | Self::HttpStatus(400 | 429 | 500..=599)
        )
    }
}

/// Result of decoding the optional initial response and comparing its SID
/// with the existing one. The host retains the actual identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamIdentity {
    MissingHeader,
    InvalidHeader,
    SameSession,
    NewSession,
}

pub enum Input {
    Connect,
    Registered,
    StreamOpened {
        status: i64,
        identity: StreamIdentity,
    },
    BodyEnded,
    Failed(Failure),
    Retry,
    Disconnect,
}

/// In addition to the delivered prefix, at most one action is needed. A
/// terminal report also finishes the channel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Effect {
    #[default]
    None,
    Register,
    Handshake,
    InitialPing,
    Reopen,
    Reconnect {
        report_close: bool,
    },
    AwaitNetwork,
    Terminate(Failure),
    Finish,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Plan {
    pub effect: Effect,
    pub delivered: usize,
    pub reset_framing: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control {
    Data,
    Close,
    Stop,
}

#[derive(Clone, Copy)]
pub struct Entry {
    pub aid: i64,
    pub control: Control,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct State {
    pub phase: Phase,
    pub highest_processed_aid: i64,
    pub attempt: i64,
}

impl State {
    pub fn advance(&mut self, input: Input) -> Plan {
        if matches!(self.phase, Phase::Failed | Phase::Closed) {
            return Plan::default();
        }
        match input {
            Input::Disconnect => self.transition(Phase::Closed, Effect::Finish, true),
            Input::Failed(failure) => self.fail(failure),
            Input::Connect if self.phase == Phase::Idle => {
                self.transition(Phase::Registering, Effect::Register, false)
            }
            Input::Retry if self.phase == Phase::Reconnecting => {
                self.transition(Phase::Registering, Effect::Register, false)
            }
            Input::Registered if self.phase == Phase::Registering => {
                self.transition(Phase::Handshaking, Effect::Handshake, false)
            }
            Input::StreamOpened { status, identity } => self.stream_opened(status, identity),
            Input::BodyEnded if matches!(self.phase, Phase::Listening | Phase::Reopening) => {
                self.attempt = 0;
                self.transition(Phase::Reopening, Effect::Reopen, true)
            }
            _ => Plan::default(),
        }
    }

    /// Only fully decoded arrays reach this method. A control and its suffix
    /// are never delivered or acknowledged.
    pub fn receive(&mut self, entries: impl IntoIterator<Item = Entry>) -> Plan {
        if self.phase != Phase::Listening {
            return Plan::default();
        }
        let mut delivered = 0;
        for entry in entries {
            let failure = match entry.control {
                Control::Data => {
                    self.highest_processed_aid = self.highest_processed_aid.max(entry.aid);
                    delivered += 1;
                    continue;
                }
                Control::Close => Failure::ServerClosed,
                Control::Stop => Failure::ServerStopped,
            };
            return Plan {
                delivered,
                ..self.fail(failure)
            };
        }
        Plan {
            delivered,
            ..Plan::default()
        }
    }

    fn stream_opened(&mut self, status: i64, identity: StreamIdentity) -> Plan {
        if status != 200 {
            return self.fail(Failure::HttpStatus(status));
        }
        match identity {
            StreamIdentity::MissingHeader if self.phase == Phase::Reopening => {
                self.transition(Phase::Listening, Effect::None, false)
            }
            StreamIdentity::SameSession
                if matches!(self.phase, Phase::Listening | Phase::Reopening) =>
            {
                self.transition(Phase::Listening, Effect::None, false)
            }
            StreamIdentity::SameSession | StreamIdentity::NewSession => {
                self.highest_processed_aid = 0;
                self.transition(Phase::Listening, Effect::InitialPing, false)
            }
            StreamIdentity::MissingHeader | StreamIdentity::InvalidHeader => {
                self.fail(Failure::NoSessionIdentifier)
            }
        }
    }

    fn fail(&mut self, failure: Failure) -> Plan {
        if !failure.is_recoverable() {
            return self.transition(Phase::Failed, Effect::Terminate(failure), true);
        }
        // A response head alone does not reset this counter. Only a clean
        // stream end demonstrates that the connection worked.
        self.attempt = self.attempt.saturating_add(1);
        let effect = if failure == Failure::Offline {
            Effect::AwaitNetwork
        } else {
            Effect::Reconnect {
                report_close: failure == Failure::ServerClosed,
            }
        };
        self.transition(Phase::Reconnecting, effect, true)
    }

    fn transition(&mut self, phase: Phase, effect: Effect, reset_framing: bool) -> Plan {
        self.phase = phase;
        Plan {
            effect,
            delivered: 0,
            reset_framing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(identity: StreamIdentity) -> Input {
        Input::StreamOpened {
            status: 200,
            identity,
        }
    }

    #[test]
    fn a_new_session_pings_once_and_only_a_clean_end_resets_the_retry_count() {
        let mut state = State::default();
        assert_eq!(state.advance(Input::Connect).effect, Effect::Register);
        assert_eq!(state.advance(Input::Connect).effect, Effect::None);
        assert_eq!(state.advance(Input::Registered).effect, Effect::Handshake);
        assert_eq!(
            state.advance(Input::Failed(Failure::Offline)).effect,
            Effect::AwaitNetwork
        );
        assert_eq!(state.advance(Input::Retry).effect, Effect::Register);
        assert_eq!(state.advance(Input::Registered).effect, Effect::Handshake);
        assert_eq!(
            state.advance(opened(StreamIdentity::NewSession)).effect,
            Effect::InitialPing
        );
        assert_eq!(state.attempt, 1);
        state.receive([Entry {
            aid: 23,
            control: Control::Data,
        }]);
        let reopen = state.advance(Input::BodyEnded);
        assert_eq!(reopen.effect, Effect::Reopen);
        assert!(reopen.reset_framing);
        assert_eq!(state.attempt, 0);
        assert_eq!(
            state.advance(opened(StreamIdentity::MissingHeader)).effect,
            Effect::None
        );
        assert_eq!(
            state.advance(opened(StreamIdentity::SameSession)).effect,
            Effect::None
        );
        assert_eq!(state.highest_processed_aid, 23);
        assert_eq!(
            state.advance(opened(StreamIdentity::NewSession)).effect,
            Effect::InitialPing
        );
        assert_eq!(state.highest_processed_aid, 0);
    }

    #[test]
    fn close_and_stop_deliver_and_acknowledge_only_the_prefix() {
        for (control, expected) in [
            (Control::Close, Effect::Reconnect { report_close: true }),
            (Control::Stop, Effect::Terminate(Failure::ServerStopped)),
        ] {
            let mut state = State {
                phase: Phase::Listening,
                ..State::default()
            };
            let plan = state.receive([
                Entry {
                    aid: 5,
                    control: Control::Data,
                },
                Entry {
                    aid: 3,
                    control: Control::Data,
                },
                Entry { aid: 90, control },
                Entry {
                    aid: 100,
                    control: Control::Data,
                },
            ]);
            assert_eq!(
                plan,
                Plan {
                    effect: expected,
                    delivered: 2,
                    reset_framing: true
                }
            );
            assert_eq!(state.highest_processed_aid, 5);
        }
    }

    #[test]
    fn response_failure_precedes_identity_and_terminal_channels_stay_closed() {
        let mut state = State {
            phase: Phase::Handshaking,
            ..State::default()
        };
        let input = Input::StreamOpened {
            status: 403,
            identity: StreamIdentity::NewSession,
        };
        let plan = state.advance(input);
        assert_eq!(plan.effect, Effect::Terminate(Failure::HttpStatus(403)));
        assert!(plan.reset_framing);
        assert_eq!(state.advance(Input::Retry).effect, Effect::None);
        assert_eq!(state.advance(Input::Disconnect).effect, Effect::None);
        assert_eq!(state.phase, Phase::Failed);
        assert_eq!(
            state.receive([Entry {
                aid: 3,
                control: Control::Data
            }]),
            Plan::default()
        );
        for status in [400, 429, 500, 599] {
            assert!(Failure::HttpStatus(status).is_recoverable());
        }
        for status in [401, 403, 404, 499, 600] {
            assert!(!Failure::HttpStatus(status).is_recoverable());
        }
    }
}
