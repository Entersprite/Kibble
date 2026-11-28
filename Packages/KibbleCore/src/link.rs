//! Account-link decisions and effect order. Credential material stays with custody.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Phase {
    Unknown = 0,
    PendingCapture = 1,
    Verified = 2,
    Installing = 3,
    Committed = 4,
    Canceling = 5,
    Duplicate = 6,
    Completed = 7,
    Canceled = 8,
    AlreadyConnected = 9,
}

impl Phase {
    pub fn from_wire(value: &[u8]) -> Self {
        match value {
            b"pendingCapture" => Self::PendingCapture,
            b"verified" => Self::Verified,
            b"installing" => Self::Installing,
            b"committed" => Self::Committed,
            b"canceling" => Self::Canceling,
            b"duplicate" => Self::Duplicate,
            b"completed" => Self::Completed,
            b"canceled" => Self::Canceled,
            b"alreadyConnected" => Self::AlreadyConnected,
            _ => Self::Unknown,
        }
    }

    #[cfg(feature = "service-ffi")]
    pub(crate) fn from_code(code: u8) -> Self {
        match code {
            1 => Self::PendingCapture,
            2 => Self::Verified,
            3 => Self::Installing,
            4 => Self::Committed,
            5 => Self::Canceling,
            6 => Self::Duplicate,
            7 => Self::Completed,
            8 => Self::Canceled,
            9 => Self::AlreadyConnected,
            _ => Self::Unknown,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Canceled | Self::AlreadyConnected
        )
    }

    pub fn permits_capture(self, expired: bool) -> bool {
        self == Self::PendingCapture && !expired
    }

    pub fn restore(self, expired: bool) -> Restore {
        match self {
            Self::Canceling => Restore::Cancel,
            Self::PendingCapture if expired => Restore::Cancel,
            Self::Verified | Self::Installing | Self::Committed | Self::Duplicate => {
                Restore::Resume
            }
            _ => Restore::Ignore,
        }
    }

    pub fn advance(self, cancel: bool, expired: bool) -> Advance {
        match self {
            Self::Completed | Self::Canceled | Self::AlreadyConnected => Advance::Return,
            Self::Committed => Advance::FinalizeCommit,
            Self::Duplicate => Advance::FinalizeDuplicate,
            Self::Canceling => Advance::Cancel,
            Self::PendingCapture | Self::Verified | Self::Installing if cancel || expired => {
                Advance::Cancel
            }
            Self::PendingCapture => Advance::Verify,
            Self::Verified | Self::Installing => Advance::Install,
            Self::Unknown => Advance::Unsupported,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Restore {
    Ignore = 0,
    Resume = 1,
    Cancel = 2,
}

#[derive(Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Advance {
    Unsupported = 0,
    Return = 1,
    FinalizeCommit = 2,
    FinalizeDuplicate = 3,
    Cancel = 4,
    Verify = 5,
    Install = 6,
}

pub enum Cleanup {
    Cancel,
    Commit { has_previous: bool },
    Duplicate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CleanupStep {
    SaveCanceling = 1,
    DiscardStaging = 2,
    EraseCandidate = 3,
    ErasePrevious = 4,
    SaveCanceled = 5,
    SaveCompleted = 6,
    SaveAlreadyConnected = 7,
}

impl Cleanup {
    pub fn steps(self) -> &'static [CleanupStep] {
        use CleanupStep::*;
        match self {
            Self::Cancel => &[SaveCanceling, DiscardStaging, EraseCandidate, SaveCanceled],
            Self::Commit { has_previous: true } => &[DiscardStaging, ErasePrevious, SaveCompleted],
            Self::Commit {
                has_previous: false,
            } => &[DiscardStaging, SaveCompleted],
            Self::Duplicate => &[DiscardStaging, EraseCandidate, SaveAlreadyConnected],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InstallStep {
    CheckActive = 1,
    SaveInstalling = 2,
    InstallCredentials = 3,
    ValidateRetirement = 4,
    ResolveDuplicate = 5,
    CommitBinding = 6,
    StartRuntime = 7,
}

pub const INSTALL_STEPS: &[InstallStep] = &[
    InstallStep::CheckActive,
    InstallStep::SaveInstalling,
    InstallStep::InstallCredentials,
    InstallStep::CheckActive,
    InstallStep::ValidateRetirement,
    InstallStep::ResolveDuplicate,
    InstallStep::CommitBinding,
    InstallStep::StartRuntime,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_and_late_cancel_preserve_durable_link_outcomes() {
        assert!(Phase::PendingCapture.permits_capture(false));
        assert!(!Phase::PendingCapture.permits_capture(true));
        assert_eq!(Phase::PendingCapture.restore(false), Restore::Ignore);
        assert_eq!(Phase::PendingCapture.restore(true), Restore::Cancel);
        assert_eq!(Phase::Installing.restore(false), Restore::Resume);
        assert_eq!(Phase::Installing.advance(false, true), Advance::Cancel);
        assert_eq!(Phase::Canceling.restore(false), Restore::Cancel);
        assert_eq!(
            Phase::Committed.advance(true, true),
            Advance::FinalizeCommit
        );
        assert_eq!(
            Phase::Duplicate.advance(true, true),
            Advance::FinalizeDuplicate
        );
        for phase in [Phase::Completed, Phase::AlreadyConnected, Phase::Canceled] {
            assert!(phase.is_terminal());
            assert_eq!(phase.restore(true), Restore::Ignore);
            assert_eq!(phase.advance(true, true), Advance::Return);
        }
        let unknown = Phase::from_wire(b"future-phase");
        assert_eq!(unknown.restore(true), Restore::Ignore);
        assert_eq!(unknown.advance(true, true), Advance::Unsupported);
    }

    #[test]
    fn installation_and_cleanup_order_protect_the_active_generation() {
        use CleanupStep::*;
        assert_eq!(
            Cleanup::Cancel.steps(),
            &[SaveCanceling, DiscardStaging, EraseCandidate, SaveCanceled]
        );
        assert_eq!(
            Cleanup::Duplicate.steps(),
            &[DiscardStaging, EraseCandidate, SaveAlreadyConnected]
        );
        assert_eq!(
            Cleanup::Commit { has_previous: true }.steps(),
            &[DiscardStaging, ErasePrevious, SaveCompleted]
        );
        assert_eq!(
            Cleanup::Commit {
                has_previous: false
            }
            .steps(),
            &[DiscardStaging, SaveCompleted]
        );
        use InstallStep::*;
        assert_eq!(
            INSTALL_STEPS,
            &[
                CheckActive,
                SaveInstalling,
                InstallCredentials,
                CheckActive,
                ValidateRetirement,
                ResolveDuplicate,
                CommitBinding,
                StartRuntime,
            ]
        );
    }
}
