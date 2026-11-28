//! Durable recovery order. A host advances through these commands only when
//! the previous effect succeeds. Registry writes precede irreversible cleanup.

use crate::service::Authentication;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AuthenticationAction {
    BeginErasure = 1,
    ResumeErasure = 2,
    AlreadyRequired = 3,
    RestartRuntime = 4,
    CleanupPending = 5,
    Overloaded = 6,
    Unsupported = 7,
}

pub fn authentication_action(
    state: Authentication,
    explicit_sign_out: bool,
    removing: bool,
    busy: bool,
) -> AuthenticationAction {
    use AuthenticationAction::*;
    if explicit_sign_out && removing {
        return CleanupPending;
    }
    match state {
        Authentication::Available if !explicit_sign_out => RestartRuntime,
        Authentication::Available if busy => Overloaded,
        Authentication::Available => BeginErasure,
        Authentication::Erasing => ResumeErasure,
        Authentication::Required => AlreadyRequired,
        Authentication::Unknown => Unsupported,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Restore {
    Inactive = 0,
    Start = 1,
    Remove = 2,
    EraseAuthentication = 3,
}

pub fn restore(state: Authentication, enabled: bool, removing: bool) -> Restore {
    if removing {
        Restore::Remove
    } else if state == Authentication::Erasing {
        Restore::EraseAuthentication
    } else if enabled && state == Authentication::Available {
        Restore::Start
    } else {
        Restore::Inactive
    }
}

pub fn can_erase_authentication(
    state: Authentication,
    removing: bool,
    changing: bool,
    generation_matches: bool,
) -> bool {
    !changing && !removing && state == Authentication::Erasing && generation_matches
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Incident {
    Ignore = 0,
    Defer = 1,
    EraseAuthentication = 2,
    StopRuntime = 3,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct IncidentFacts {
    pub shutting_down: bool,
    pub removing: bool,
    pub generation_matches: bool,
    pub instance_matches: bool,
    pub maintaining: bool,
    pub changing: bool,
    pub authentication_fault: bool,
}

pub fn runtime_incident(facts: IncidentFacts) -> Incident {
    if facts.shutting_down
        || facts.removing
        || !facts.generation_matches
        || !facts.instance_matches
        || facts.maintaining
    {
        Incident::Ignore
    } else if facts.changing {
        Incident::Defer
    } else if facts.authentication_fault {
        Incident::EraseAuthentication
    } else {
        Incident::StopRuntime
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CleanupStep {
    DrainRuntime = 1,
    ConfirmAuthenticationIntent = 2,
    RetireCredentials = 3,
    EraseTransfers = 4,
    EraseProjection = 5,
    RequireSignIn = 6,
    CommitRemovalIntent = 7,
    FinishLinks = 8,
    ForgetSettings = 9,
    CompleteRemoval = 10,
}

pub enum Cleanup {
    Authentication,
    Removal { forget_settings: bool },
}

impl Cleanup {
    pub fn steps(self) -> &'static [CleanupStep] {
        use CleanupStep::*;
        match self {
            Self::Authentication => &[
                DrainRuntime,
                ConfirmAuthenticationIntent,
                RetireCredentials,
                EraseTransfers,
                EraseProjection,
                RequireSignIn,
            ],
            Self::Removal {
                forget_settings: false,
            } => &[
                CommitRemovalIntent,
                DrainRuntime,
                FinishLinks,
                RetireCredentials,
                EraseTransfers,
                EraseProjection,
                CompleteRemoval,
            ],
            Self::Removal {
                forget_settings: true,
            } => &[
                CommitRemovalIntent,
                DrainRuntime,
                FinishLinks,
                RetireCredentials,
                EraseTransfers,
                EraseProjection,
                ForgetSettings,
                CompleteRemoval,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_recovers_removal_before_authentication_and_never_starts_a_pending_account() {
        use Authentication::*;
        for state in [Available, Erasing, Required, Unknown] {
            assert_eq!(restore(state, true, true), Restore::Remove);
        }
        assert_eq!(restore(Erasing, false, false), Restore::EraseAuthentication);
        assert_eq!(restore(Required, true, false), Restore::Inactive);
        assert_eq!(restore(Available, true, false), Restore::Start);
        assert_eq!(restore(Available, false, false), Restore::Inactive);
        assert_eq!(restore(Unknown, true, false), Restore::Inactive);
        assert!(can_erase_authentication(Erasing, false, false, true));
        assert!(!can_erase_authentication(Erasing, false, false, false));
        assert!(!can_erase_authentication(Erasing, true, false, true));
        assert!(!can_erase_authentication(Erasing, false, true, true));
    }

    #[test]
    fn explicit_signout_and_retry_keep_lifecycle_refusal_order() {
        use Authentication::*;
        use AuthenticationAction::*;
        assert_eq!(
            authentication_action(Unknown, true, true, true),
            CleanupPending
        );
        assert_eq!(
            authentication_action(Unknown, true, false, true),
            Unsupported
        );
        assert_eq!(
            authentication_action(Available, true, false, true),
            Overloaded
        );
        assert_eq!(
            authentication_action(Available, true, false, false),
            BeginErasure
        );
        assert_eq!(
            authentication_action(Available, false, false, true),
            RestartRuntime
        );
        assert_eq!(
            authentication_action(Erasing, true, false, true),
            ResumeErasure
        );
        assert_eq!(
            authentication_action(Erasing, false, false, true),
            ResumeErasure
        );
        assert_eq!(
            authentication_action(Required, true, false, true),
            AlreadyRequired
        );
    }

    #[test]
    fn stale_or_duplicate_incidents_never_authorize_retirement() {
        let current = IncidentFacts {
            shutting_down: false,
            removing: false,
            generation_matches: true,
            instance_matches: true,
            maintaining: false,
            changing: false,
            authentication_fault: true,
        };
        assert_eq!(runtime_incident(current), Incident::EraseAuthentication);
        assert_eq!(
            runtime_incident(IncidentFacts {
                authentication_fault: false,
                ..current
            }),
            Incident::StopRuntime
        );
        assert_eq!(
            runtime_incident(IncidentFacts {
                changing: true,
                ..current
            }),
            Incident::Defer
        );
        for rejected in [
            IncidentFacts {
                generation_matches: false,
                changing: true,
                ..current
            },
            IncidentFacts {
                instance_matches: false,
                ..current
            },
            IncidentFacts {
                maintaining: true,
                ..current
            },
            IncidentFacts {
                removing: true,
                ..current
            },
            IncidentFacts {
                shutting_down: true,
                ..current
            },
        ] {
            assert_eq!(runtime_incident(rejected), Incident::Ignore);
        }
    }

    #[test]
    fn durable_intent_and_drain_precede_vault_and_file_effects() {
        use CleanupStep::*;
        assert_eq!(
            Cleanup::Authentication.steps(),
            &[
                DrainRuntime,
                ConfirmAuthenticationIntent,
                RetireCredentials,
                EraseTransfers,
                EraseProjection,
                RequireSignIn,
            ]
        );
        assert_eq!(
            Cleanup::Removal {
                forget_settings: true
            }
            .steps(),
            &[
                CommitRemovalIntent,
                DrainRuntime,
                FinishLinks,
                RetireCredentials,
                EraseTransfers,
                EraseProjection,
                ForgetSettings,
                CompleteRemoval,
            ]
        );
        assert!(
            !Cleanup::Removal {
                forget_settings: false
            }
            .steps()
            .contains(&ForgetSettings)
        );
    }
}
