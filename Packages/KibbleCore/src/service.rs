//! Admission for serialized service requests. The transport establishes the
//! session and the account owner supplies its current state before admission.

pub const MAXIMUM_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Failure {
    IncompatibleVersion = 1,
    Overloaded,
    DeadlineExceeded,
    AccountRequired,
    NotAuthorized,
    StaleAccount,
    AccountDisabled,
    AccountCleanupPending,
    AuthenticationRequired,
    UnsupportedOperation,
}

impl Failure {
    pub const fn wire_code(self) -> &'static str {
        match self {
            Self::IncompatibleVersion => "incompatibleVersion",
            Self::Overloaded => "overloaded",
            Self::DeadlineExceeded => "deadlineExceeded",
            Self::AccountRequired => "accountRequired",
            Self::NotAuthorized => "notAuthorized",
            Self::StaleAccount => "staleAccount",
            Self::AccountDisabled => "accountDisabled",
            Self::AccountCleanupPending => "accountCleanupPending",
            Self::AuthenticationRequired => "authenticationRequired",
            Self::UnsupportedOperation => "unsupportedOperation",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Authentication {
    Available,
    Erasing,
    Required,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AccountState {
    pub revision_matches: bool,
    pub removing: bool,
    pub enabled: bool,
    pub changing: bool,
    pub running: bool,
    pub authentication: Authentication,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccountAccess {
    Missing,
    Unauthorized,
    Authorized(AccountState),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum ControlRoute {
    Metadata = 1,
    ListAccounts,
    ReorderAccounts,
    ListAccountLinks,
    AccountLink,
    RetryRecovery,
    SetEnabled,
    Remove,
    SignOut,
    Policy,
    GetOperation,
    Runtime,
}

pub fn check_version(supported_major: u64, request_major: u64) -> Result<(), Failure> {
    require(
        supported_major == request_major,
        Failure::IncompatibleVersion,
    )
}

pub fn check_availability(ready: bool, deadline_expired: bool) -> Result<(), Failure> {
    require(ready, Failure::Overloaded)?;
    require(!deadline_expired, Failure::DeadlineExceeded)
}

pub fn route_control(operation: &[u8], access: AccountAccess) -> Result<ControlRoute, Failure> {
    use ControlRoute as Route;
    match operation {
        b"getServiceInfo" | b"getDefaultPolicy" | b"setDefaultPolicy" => {
            return Ok(Route::Metadata);
        }
        b"listAccounts" => return Ok(Route::ListAccounts),
        b"reorderAccounts" => return Ok(Route::ReorderAccounts),
        b"listAccountLinks" => return Ok(Route::ListAccountLinks),
        b"beginAccountLink" | b"getAccountLink" | b"completeAccountLink" | b"cancelAccountLink" => {
            return Ok(Route::AccountLink);
        }
        _ => {}
    }

    let account = match access {
        AccountAccess::Missing => return Err(Failure::AccountRequired),
        AccountAccess::Unauthorized => return Err(Failure::NotAuthorized),
        AccountAccess::Authorized(account) => account,
    };
    require(account.revision_matches, Failure::StaleAccount)?;
    require(
        !account.removing || operation == b"removeAccount",
        Failure::AccountDisabled,
    )?;

    match operation {
        b"retryAccountRecovery" => Ok(Route::RetryRecovery),
        b"setAccountEnabled" => Ok(Route::SetEnabled),
        b"removeAccount" => Ok(Route::Remove),
        b"signOutAccount" => Ok(Route::SignOut),
        b"getAccountPolicy" | b"setAccountPolicy" => {
            require(!account.changing, Failure::Overloaded)?;
            Ok(Route::Policy)
        }
        b"getOperation" => {
            check_authentication(account.authentication)?;
            require(!account.changing, Failure::Overloaded)?;
            Ok(Route::GetOperation)
        }
        _ => {
            check_authentication(account.authentication)?;
            check_runtime(account)?;
            Ok(Route::Runtime)
        }
    }
}

/// Called after header negotiation and binary body validation.
pub fn admit_binary(access: AccountAccess) -> Result<(), Failure> {
    let account = authorized(access)?;
    require(account.revision_matches, Failure::StaleAccount)?;
    check_authentication(account.authentication)?;
    require(!account.removing, Failure::AccountDisabled)?;
    check_runtime(account)
}

/// Called after header negotiation, deadline checks and payload decoding.
pub fn admit_stream(ready: bool, access: AccountAccess) -> Result<(), Failure> {
    require(ready, Failure::NotAuthorized)?;
    let account = authorized(access)?;
    require(!account.removing, Failure::NotAuthorized)?;
    require(account.revision_matches, Failure::StaleAccount)?;
    check_runtime(account)
}

fn authorized(access: AccountAccess) -> Result<AccountState, Failure> {
    match access {
        AccountAccess::Authorized(account) => Ok(account),
        _ => Err(Failure::NotAuthorized),
    }
}

fn check_runtime(account: AccountState) -> Result<(), Failure> {
    require(
        account.enabled && !account.changing,
        Failure::AccountDisabled,
    )?;
    require(account.running, Failure::Overloaded)
}

fn check_authentication(authentication: Authentication) -> Result<(), Failure> {
    match authentication {
        Authentication::Available => Ok(()),
        Authentication::Erasing => Err(Failure::AccountCleanupPending),
        Authentication::Required => Err(Failure::AuthenticationRequired),
        Authentication::Unknown => Err(Failure::UnsupportedOperation),
    }
}

fn require(condition: bool, failure: Failure) -> Result<(), Failure> {
    if condition { Ok(()) } else { Err(failure) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active() -> AccountState {
        AccountState {
            revision_matches: true,
            removing: false,
            enabled: true,
            changing: false,
            running: true,
            authentication: Authentication::Available,
        }
    }

    #[test]
    fn control_only_routes_authorized_current_account_requests() {
        assert_eq!(
            route_control(b"listAccounts", AccountAccess::Missing),
            Ok(ControlRoute::ListAccounts)
        );
        assert_eq!(
            route_control(b"loadConversations", AccountAccess::Missing),
            Err(Failure::AccountRequired)
        );
        assert_eq!(
            route_control(b"loadConversations", AccountAccess::Unauthorized),
            Err(Failure::NotAuthorized)
        );
        let mut account = active();
        account.revision_matches = false;
        assert_eq!(
            route_control(b"loadConversations", AccountAccess::Authorized(account)),
            Err(Failure::StaleAccount)
        );
    }

    #[test]
    fn disabled_accounts_allow_operation_recovery_and_remove_resumes() {
        let mut account = active();
        account.enabled = false;
        account.running = false;
        assert_eq!(
            route_control(b"getOperation", AccountAccess::Authorized(account)),
            Ok(ControlRoute::GetOperation)
        );
        assert_eq!(
            route_control(b"loadConversations", AccountAccess::Authorized(account)),
            Err(Failure::AccountDisabled)
        );
        account.removing = true;
        account.authentication = Authentication::Erasing;
        assert_eq!(
            route_control(b"getOperation", AccountAccess::Authorized(account)),
            Err(Failure::AccountDisabled)
        );
        assert_eq!(
            route_control(b"removeAccount", AccountAccess::Authorized(account)),
            Ok(ControlRoute::Remove)
        );
    }

    #[test]
    fn binary_and_stream_preserve_distinct_refusal_precedence() {
        let mut account = active();
        account.removing = true;
        account.authentication = Authentication::Required;
        assert_eq!(
            admit_binary(AccountAccess::Authorized(account)),
            Err(Failure::AuthenticationRequired)
        );
        assert_eq!(
            admit_stream(true, AccountAccess::Authorized(account)),
            Err(Failure::NotAuthorized)
        );
        account.revision_matches = false;
        assert_eq!(
            admit_binary(AccountAccess::Authorized(account)),
            Err(Failure::StaleAccount)
        );
        assert_eq!(
            admit_stream(true, AccountAccess::Authorized(account)),
            Err(Failure::NotAuthorized)
        );
        assert_eq!(
            admit_stream(false, AccountAccess::Authorized(active())),
            Err(Failure::NotAuthorized)
        );
    }
}
