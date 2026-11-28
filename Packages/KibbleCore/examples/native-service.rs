//! One-request-per-line host for exercising the shared backend on existing
//! databases. Database locations and session grants are local process arguments.

#[path = "native_service/provider.rs"]
mod provider;

use chrono::DateTime;
use kibble_core::service_wire::WireError;
use kibble_core::service_wire::host::{ControlHost, EndpointError, RequestStart, Session};
use std::ffi::CString;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::SystemTime;

const USAGE: &str = "native-service REGISTRY INSTANCE PRINCIPAL DEVICE [--grant ACCOUNT] \
    [--all-accounts] [--allow-links] [--bind ACCOUNT DATABASE] [--watch | --events] \
    [--write-policies | --ingest ACCOUNT | --command-fixture ACCOUNT] [--now RFC3339]";

enum Lane {
    Control,
    Accounts,
    Events,
}

fn required(args: &mut impl Iterator<Item = String>) -> io::Result<String> {
    args.next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let registry = required(&mut args)?;
    let instance = required(&mut args)?;
    let principal = required(&mut args)?;
    let device = required(&mut args)?;
    let mut grants = Vec::new();
    let mut all_accounts = false;
    let mut can_link = false;
    let mut lane = Lane::Control;
    let mut bindings = Vec::new();
    let mut write_policies = false;
    let mut fixed_time = None;
    let mut ingest = None;
    let mut command_fixture = None;
    while let Some(option) = args.next() {
        match option.as_str() {
            "--grant" => grants.push(required(&mut args)?),
            "--all-accounts" => all_accounts = true,
            "--allow-links" => can_link = true,
            "--watch" if matches!(lane, Lane::Control) => lane = Lane::Accounts,
            "--events" if matches!(lane, Lane::Control) => lane = Lane::Events,
            "--write-policies" => write_policies = true,
            "--ingest" => ingest = Some(required(&mut args)?),
            "--command-fixture" => command_fixture = Some(required(&mut args)?),
            "--now" => {
                fixed_time = Some(DateTime::parse_from_rfc3339(&required(&mut args)?)?.to_utc())
            }
            "--bind" => {
                let account = required(&mut args)?;
                let path = CString::new(required(&mut args)?)?;
                bindings.push((account, path));
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE).into()),
        }
    }
    if command_fixture.is_some() && (ingest.is_some() || !matches!(lane, Lane::Control)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE).into());
    }
    let mut host = if write_policies || ingest.is_some() || command_fixture.is_some() {
        let path = Path::new(&registry);
        let directory = path
            .parent()
            .filter(|_| {
                path.file_name()
                    .is_some_and(|name| name == "registry.sqlite")
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "A writable registry must be named registry.sqlite",
                )
            })?;
        ControlHost::open_writable(directory, instance).map_err(|error| {
            io::Error::other(format!(
                "Could not open the writable control registry: {error:?}"
            ))
        })?
    } else {
        ControlHost::open(&CString::new(registry)?, instance).map_err(|error| {
            io::Error::other(format!("Could not open the control registry: {error:?}"))
        })?
    };
    for (account, path) in bindings {
        host.bind_account(&account, &path).map_err(|error| {
            io::Error::other(format!("Could not open the account database: {error:?}"))
        })?;
    }
    if let Some(account) = ingest {
        if !matches!(lane, Lane::Control) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE).into());
        }
        return provider::run(&mut host, &account, fixed_time);
    }
    let grants: Vec<_> = grants.iter().map(String::as_str).collect();
    let session = Session {
        principal: &principal,
        device: &device,
        session: "native-service-fixture",
        account_grants: &grants,
        all_accounts,
        can_link,
    };
    let fixture_provider = command_fixture
        .map(|account| {
            host.open_provider(
                &account,
                fixed_time.unwrap_or_else(|| SystemTime::now().into()),
            )
        })
        .transpose()
        .map_err(|error| {
            io::Error::other(format!("Could not open the command fixture: {error:?}"))
        })?;
    let mut attempts = 0;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let now = fixed_time.unwrap_or_else(|| SystemTime::now().into());
        let (prefix, reply) = match lane {
            Lane::Control => {
                let reply = if let Some(owner) = &fixture_provider {
                    host.start_request(line.as_bytes(), session, now).and_then(
                        |start| match start {
                            RequestStart::Reply(bytes) => Ok(bytes),
                            #[cfg(feature = "service-runtime")]
                            RequestStart::SetAccountEnabled(_)
                            | RequestStart::RunAccountLink(_)
                            | RequestStart::RunAccountCleanup(_)
                            | RequestStart::LoadMembers(_)
                            | RequestStart::LoadHistory(_)
                            | RequestStart::LoadDirectory(_)
                            | RequestStart::SetThreadFollowed(_)
                            | RequestStart::MessageLabels(_)
                            | RequestStart::LoadStars(_)
                            | RequestStart::SearchMessages(_)
                            | RequestStart::ReadPeople(_)
                            | RequestStart::Management(_)
                            | RequestStart::WriteConversation(_)
                            | RequestStart::SyncedDrafts(_)
                            | RequestStart::Scheduled(_)
                            | RequestStart::Blocked(_)
                            | RequestStart::WaitQuery(_)
                            | RequestStart::WaitCallState(_)
                            | RequestStart::WaitCallCommand(_)
                            | RequestStart::MeetingJoin(_)
                            | RequestStart::MeetingLink(_)
                            | RequestStart::WaitTypingPolicy(_) => Err(EndpointError::Refused(
                                kibble_core::service::Failure::UnsupportedOperation,
                            )),
                            #[cfg(feature = "provider-http")]
                            RequestStart::Download { .. }
                            | RequestStart::CancelTransfer(_)
                            | RequestStart::BeginUpload(_)
                            | RequestStart::FinalizeUpload(_)
                            | RequestStart::WaitUpload(_) => Err(EndpointError::Refused(
                                kibble_core::service::Failure::UnsupportedOperation,
                            )),
                            RequestStart::Dispatch(mut dispatch) => {
                                let outcome = if let Some(command) =
                                    host.take_command(&mut dispatch, owner, now)
                                {
                                    attempts += 1;
                                    provider::fixture_outcome(command.into_value())
                                } else {
                                    kibble_core::service_wire::host::CommandOutcome::NotSubmitted
                                };
                                host.complete_command(dispatch, outcome)
                            }
                        },
                    )
                } else {
                    host.handle(line.as_bytes(), session, now)
                };
                ("reply ", reply)
            }
            Lane::Accounts => (
                "account-state ",
                host.account_snapshot(line.as_bytes(), session, now),
            ),
            Lane::Events => (
                "event-page ",
                host.event_page(line.as_bytes(), session, now),
            ),
        };
        match reply {
            Ok(bytes) => {
                output.write_all(prefix.as_bytes())?;
                output.write_all(&bytes)?;
                output.write_all(b"\n")?;
            }
            Err(EndpointError::Decode(error)) => {
                writeln!(output, "decode-error {}", decode_name(error))?
            }
            Err(EndpointError::Refused(error)) => {
                writeln!(output, "service-error {}", error.wire_code())?
            }
            Err(EndpointError::AttachmentExpired) => {
                writeln!(output, "service-error clientAttachmentExpired")?
            }
            Err(EndpointError::FrameTooLarge) => writeln!(output, "service-error frameTooLarge")?,
            Err(EndpointError::Storage | EndpointError::Encode(_)) => {
                writeln!(output, "decode-error other")?
            }
        }
        output.flush()?;
    }
    if fixture_provider.is_some() {
        writeln!(output, "provider-attempts {attempts}")?;
    }
    host.shutdown();
    Ok(())
}

fn decode_name(error: WireError) -> &'static str {
    match error {
        WireError::MissingField => "keyNotFound",
        WireError::WrongType => "typeMismatch",
        WireError::NullField => "valueNotFound",
        WireError::InvalidValue => "other",
    }
}
