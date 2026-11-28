//! In-memory account lifetime, provider startup, and reconciliation decisions. The owner
//! serializes access and executes cancellation, storage, and provider effects.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Phase {
    Idle = 0,
    Started = 1,
    Quarantined = 2,
    Draining = 3,
    DrainingQuarantined = 4,
    Stopped = 5,
    StoppedQuarantined = 6,
}

impl Phase {
    pub fn stopped(self) -> bool {
        matches!(
            self,
            Self::Draining | Self::DrainingQuarantined | Self::Stopped | Self::StoppedQuarantined
        )
    }

    pub fn quarantined(self) -> bool {
        matches!(
            self,
            Self::Quarantined | Self::DrainingQuarantined | Self::StoppedQuarantined
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Start,
    Quarantine,
    Stop,
    Drained,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Transition {
    Ignore = 0,
    Proceed = 1,
    WaitForDrain = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lane {
    Work,
    Transport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Access {
    Ready = 0,
    Disabled = 1,
    CleanupPending = 2,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Lifecycle {
    epoch: u64,
    phase: Phase,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            epoch: 1,
            phase: Phase::Idle,
        }
    }
}

impl Lifecycle {
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    #[cfg(feature = "service-ffi")]
    pub(crate) fn from_snapshot(epoch: u64, phase: Phase) -> Self {
        Self { epoch, phase }
    }

    pub fn transition(&mut self, command: Command) -> Transition {
        use Phase::*;
        self.phase = match (command, self.phase) {
            (Command::Start, Idle) => Started,
            (Command::Quarantine, Idle | Started) => Quarantined,
            (Command::Stop, Idle | Started) => Draining,
            (Command::Stop, Quarantined) => DrainingQuarantined,
            (Command::Stop, Draining | DrainingQuarantined) => return Transition::WaitForDrain,
            (Command::Drained, Draining) => Stopped,
            (Command::Drained, DrainingQuarantined) => StoppedQuarantined,
            _ => return Transition::Ignore,
        };
        if matches!(command, Command::Quarantine | Command::Stop) {
            self.epoch = self.epoch.saturating_add(1);
        }
        Transition::Proceed
    }

    /// The owner supplies None when the token belongs to a different runtime.
    /// Transport openings historically report a stopped account before cleanup.
    pub fn access(&self, epoch: Option<u64>, lane: Lane) -> Access {
        if lane == Lane::Transport && self.phase.stopped() {
            Access::Disabled
        } else if self.phase.quarantined() {
            Access::CleanupPending
        } else if self.phase.stopped() || epoch != Some(self.epoch) {
            Access::Disabled
        } else {
            Access::Ready
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderError {
    Other,
    NotAuthenticated,
    SessionExpired,
    Transport,
    Server(i64),
    RateLimited(RetryDelay),
}

/// Signed, normalized components of a delay. Keep the host's precision when
/// the provider supplies a fractional Retry-After value.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
#[repr(C)]
pub struct RetryDelay {
    pub seconds: i64,
    pub attoseconds: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupFailure {
    Report,
    Quarantine,
    Retry(RetryDelay),
}

pub fn startup_failure(installed: bool, attempt: u64, error: ProviderError) -> StartupFailure {
    let hint = match error {
        ProviderError::NotAuthenticated | ProviderError::SessionExpired => {
            return StartupFailure::Quarantine;
        }
        ProviderError::Transport | ProviderError::Server(429 | 500..=599) => RetryDelay::default(),
        ProviderError::RateLimited(delay) => delay,
        ProviderError::Other | ProviderError::Server(_) => return StartupFailure::Report,
    };
    if !installed {
        return StartupFailure::Report;
    }
    let backoff = RetryDelay {
        seconds: 1 << attempt.saturating_sub(1).min(5),
        attoseconds: 0,
    };
    StartupFailure::Retry(backoff.max(hint))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderSignal {
    Event,
    BackendError(ProviderError),
    ResourceError(ProviderError),
    Identity { matches_account: bool },
}

pub fn accepts_provider_signal(signal: ProviderSignal) -> bool {
    !matches!(
        signal,
        ProviderSignal::BackendError(
            ProviderError::NotAuthenticated | ProviderError::SessionExpired
        ) | ProviderSignal::ResourceError(ProviderError::SessionExpired)
            | ProviderSignal::Identity {
                matches_account: false
            }
    )
}

/// Retry bounded background reads under admission pressure before reporting
/// a refresh failure. Mutating requests do not use this policy.
pub fn reconciliation_retry(attempt: usize, overloaded: bool) -> Option<u32> {
    match (attempt, overloaded) {
        (0, true) => Some(250),
        (1, true) => Some(500),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciliation_retries_only_overloaded_reads_and_stops_after_three_attempts() {
        assert_eq!(reconciliation_retry(0, false), None);
        assert_eq!(reconciliation_retry(0, true), Some(250));
        assert_eq!(reconciliation_retry(1, true), Some(500));
        assert_eq!(reconciliation_retry(2, true), None);
        assert_eq!(reconciliation_retry(usize::MAX, true), None);
    }

    #[test]
    fn admission_rejects_foreign_tokens_and_preserves_quarantine_precedence() {
        let mut lifecycle = Lifecycle::default();
        let epoch = lifecycle.epoch();
        assert_eq!(lifecycle.access(Some(epoch), Lane::Work), Access::Ready);
        assert_eq!(lifecycle.access(None, Lane::Work), Access::Disabled);
        assert_eq!(lifecycle.transition(Command::Start), Transition::Proceed);
        assert_eq!(lifecycle.transition(Command::Start), Transition::Ignore);
        assert_eq!(lifecycle.epoch(), epoch);
        assert_eq!(
            lifecycle.transition(Command::Quarantine),
            Transition::Proceed
        );
        assert_ne!(lifecycle.epoch(), epoch);
        assert_eq!(
            lifecycle.transition(Command::Quarantine),
            Transition::Ignore
        );
        assert_eq!(
            lifecycle.access(Some(epoch), Lane::Work),
            Access::CleanupPending
        );
        assert_eq!(
            lifecycle.access(Some(lifecycle.epoch()), Lane::Transport),
            Access::CleanupPending
        );

        assert_eq!(lifecycle.transition(Command::Stop), Transition::Proceed);
        assert_eq!(
            lifecycle.transition(Command::Stop),
            Transition::WaitForDrain
        );
        assert_eq!(
            lifecycle.access(Some(epoch), Lane::Work),
            Access::CleanupPending
        );
        assert_eq!(
            lifecycle.access(Some(epoch), Lane::Transport),
            Access::Disabled
        );
        assert_eq!(lifecycle.transition(Command::Drained), Transition::Proceed);
        assert_eq!(lifecycle.transition(Command::Stop), Transition::Ignore);
        assert_eq!(lifecycle.transition(Command::Start), Transition::Ignore);
        assert_eq!(lifecycle.phase(), Phase::StoppedQuarantined);
    }

    #[test]
    fn ordinary_stop_fences_running_work_before_startup_or_drain_can_complete() {
        let mut lifecycle = Lifecycle::default();
        let epoch = lifecycle.epoch();
        assert_eq!(lifecycle.transition(Command::Drained), Transition::Ignore);
        assert_eq!(lifecycle.transition(Command::Stop), Transition::Proceed);
        let stopping = lifecycle.epoch();
        assert_ne!(stopping, epoch);
        assert_eq!(lifecycle.access(Some(epoch), Lane::Work), Access::Disabled);
        assert_eq!(
            lifecycle.access(Some(stopping), Lane::Work),
            Access::Disabled
        );
        assert_eq!(
            lifecycle.transition(Command::Quarantine),
            Transition::Ignore
        );
        assert_eq!(lifecycle.transition(Command::Start), Transition::Ignore);
        assert_eq!(lifecycle.transition(Command::Drained), Transition::Proceed);
        assert_eq!(lifecycle.epoch(), stopping);
    }

    #[test]
    fn startup_uses_the_provider_hint_and_caps_its_exponential_backoff() {
        use ProviderError::*;
        use StartupFailure::*;
        for (attempt, seconds) in [(1, 1), (2, 2), (6, 32), (7, 32), (u64::MAX, 32)] {
            let expected = RetryDelay {
                seconds,
                attoseconds: 0,
            };
            assert_eq!(startup_failure(true, attempt, Transport), Retry(expected));
            assert_eq!(startup_failure(true, attempt, Server(429)), Retry(expected));
            assert_eq!(startup_failure(true, attempt, Server(599)), Retry(expected));
        }
        let hint = RetryDelay {
            seconds: 32,
            attoseconds: 123,
        };
        assert_eq!(startup_failure(true, 8, RateLimited(hint)), Retry(hint));
        assert_eq!(startup_failure(false, 1, RateLimited(hint)), Report);
        assert_eq!(startup_failure(false, 1, Transport), Report);
        for status in [0, 400, 499, 600] {
            assert_eq!(startup_failure(true, 1, Server(status)), Report);
        }
        assert_eq!(startup_failure(false, 1, SessionExpired), Quarantine);
        assert_eq!(startup_failure(true, 1, NotAuthenticated), Quarantine);
    }

    #[test]
    fn resource_authentication_errors_are_distinct_from_fatal_provider_signals() {
        use ProviderError::*;
        use ProviderSignal::*;
        assert!(accepts_provider_signal(Event));
        assert!(accepts_provider_signal(BackendError(Transport)));
        assert!(!accepts_provider_signal(BackendError(NotAuthenticated)));
        assert!(!accepts_provider_signal(BackendError(SessionExpired)));
        assert!(accepts_provider_signal(ResourceError(NotAuthenticated)));
        assert!(!accepts_provider_signal(ResourceError(SessionExpired)));
        assert!(accepts_provider_signal(Identity {
            matches_account: true
        }));
        assert!(!accepts_provider_signal(Identity {
            matches_account: false
        }));
    }
}
