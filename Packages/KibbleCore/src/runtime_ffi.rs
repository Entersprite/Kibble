use crate::provider_batch::{self, Checkpoints};
use crate::runtime::{
    Command, Lane, Lifecycle, Phase, ProviderError, ProviderSignal, RetryDelay, StartupFailure,
    Transition, accepts_provider_signal, reconciliation_retry, startup_failure,
};

#[unsafe(no_mangle)]
pub extern "C" fn kibble_provider_accepts_ingress(
    events: usize,
    conversations: usize,
    removals: usize,
    checkpoints: Checkpoints,
) -> bool {
    provider_batch::accepts_ingress(events, conversations, removals, checkpoints)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_provider_accepts_storage(
    id_bytes: usize,
    events: usize,
    checkpoints: Checkpoints,
) -> bool {
    provider_batch::accepts_storage(id_bytes, events, checkpoints)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_provider_fits_projection(encoded_bytes: usize) -> bool {
    provider_batch::fits_projection(encoded_bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_reconciliation_delay(attempt: usize, overloaded: bool) -> u32 {
    reconciliation_retry(attempt, overloaded).unwrap_or_default()
}

#[repr(C)]
pub struct RuntimeState {
    epoch: u64,
    phase: u8,
    stopped: bool,
    quarantined: bool,
}

impl RuntimeState {
    fn lifecycle(self) -> Lifecycle {
        let phase = match self.phase {
            0 => Phase::Idle,
            1 => Phase::Started,
            2 => Phase::Quarantined,
            3 => Phase::Draining,
            4 => Phase::DrainingQuarantined,
            5 => Phase::Stopped,
            _ => Phase::StoppedQuarantined,
        };
        Lifecycle::from_snapshot(self.epoch, phase)
    }
}

impl From<Lifecycle> for RuntimeState {
    fn from(lifecycle: Lifecycle) -> Self {
        let phase = lifecycle.phase();
        Self {
            epoch: lifecycle.epoch(),
            phase: phase as u8,
            stopped: phase.stopped(),
            quarantined: phase.quarantined(),
        }
    }
}

#[repr(C)]
pub struct RuntimeTransition {
    state: RuntimeState,
    decision: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_new() -> RuntimeState {
    Lifecycle::default().into()
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_transition(state: RuntimeState, command: u8) -> RuntimeTransition {
    let mut lifecycle = state.lifecycle();
    let command = match command {
        0 => Some(Command::Start),
        1 => Some(Command::Quarantine),
        2 => Some(Command::Stop),
        3 => Some(Command::Drained),
        _ => None,
    };
    let result = command.map_or(Transition::Ignore, |command| lifecycle.transition(command));
    RuntimeTransition {
        state: lifecycle.into(),
        decision: result as u8,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_access(
    state: RuntimeState,
    epoch: u64,
    belongs_to_runtime: bool,
    transport: bool,
) -> u8 {
    let lane = if transport {
        Lane::Transport
    } else {
        Lane::Work
    };
    state
        .lifecycle()
        .access(belongs_to_runtime.then_some(epoch), lane) as u8
}

#[repr(C)]
pub struct ErrorFacts {
    status: i64,
    retry_after: RetryDelay,
    kind: u8,
}

impl ErrorFacts {
    fn provider_error(self) -> ProviderError {
        match self.kind {
            1 => ProviderError::NotAuthenticated,
            2 => ProviderError::SessionExpired,
            3 => ProviderError::Transport,
            4 => ProviderError::Server(self.status),
            5 => ProviderError::RateLimited(self.retry_after),
            _ => ProviderError::Other,
        }
    }
}

#[repr(C)]
pub struct FailurePlan {
    wait: RetryDelay,
    action: u8,
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_startup_failure(
    installed: bool,
    attempt: u64,
    error: ErrorFacts,
) -> FailurePlan {
    let (action, wait) = match startup_failure(installed, attempt, error.provider_error()) {
        StartupFailure::Report => (0, RetryDelay::default()),
        StartupFailure::Quarantine => (1, RetryDelay::default()),
        StartupFailure::Retry(wait) => (2, wait),
    };
    FailurePlan { wait, action }
}

#[unsafe(no_mangle)]
pub extern "C" fn kibble_runtime_accepts_provider_signal(
    signal: u8,
    error: ErrorFacts,
    identity_matches: bool,
) -> bool {
    let signal = match signal {
        1 => ProviderSignal::BackendError(error.provider_error()),
        2 => ProviderSignal::ResourceError(error.provider_error()),
        3 => ProviderSignal::Identity {
            matches_account: identity_matches,
        },
        _ => ProviderSignal::Event,
    };
    accepts_provider_signal(signal)
}
