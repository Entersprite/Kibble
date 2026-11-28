use super::{
    ControlHost, OperationFailure, Request, Session, Version, account_access,
    linking::execution::{self, AccountEffect, Outcome},
    provider::commands::storage_failure,
    records::{Record, account_summary, accounts, equivalent, equivalent_bytes, identity},
    refusal,
};
use crate::{
    account_recovery::{self, AuthenticationAction, Cleanup, CleanupStep, Restore},
    service::{self, Authentication, Failure},
    storage::{Error, RegistryAccount},
};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use chrono::{DateTime, Utc};
use core::cell::RefCell;
use serde_json::{Value, json};
use std::{fs, io, path::Path, string::String, vec::Vec};

pub(super) enum Start {
    Summary(Value),
    Join(String),
    Run(Teardown),
}

pub(super) struct Teardown {
    record: Record,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Authentication,
    Removal,
    Restart,
}

impl ControlHost {
    pub(super) fn record_authentication_loss(&mut self, record: Record) -> Result<(), Error> {
        let key = identity(&record.id);
        if !self.link_work.enabled || self.transition_active(&key) {
            return Ok(());
        }
        self.registry.write(|store| begin_erasure(store, &record))?;
        self.authentication_losses.insert(
            key,
            Teardown {
                record,
                kind: Kind::Authentication,
            },
        );
        Ok(())
    }

    pub(super) fn transition_active(&self, key: &str) -> bool {
        self.disabling.contains_key(key)
            || self.link_work.holds_account(key)
            || self.teardowns.contains_key(key)
    }

    pub(super) fn start_teardown(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Start, OperationFailure> {
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        service::check_availability(
            self.ready,
            request.deadline.is_some_and(|deadline| deadline <= now),
        )
        .map_err(refusal)?;
        let key = request
            .header
            .account_id
            .as_deref()
            .map(identity)
            .ok_or_else(|| refusal(Failure::AccountRequired))?;
        let fields = request.payload.as_object().ok_or_else(invalid)?;
        let forgets = match fields.get("forgetsSettings") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            _ if request.operation == "removeAccount" => return Err(invalid()),
            _ => false,
        };
        let changing = self.transition_active(&key);
        self.registry
            .write(|store| {
                let Some(mut record) = accounts(store)?
                    .remove(&key)
                    .filter(|record| record.visible(context))
                else {
                    return Ok(Err(refusal(Failure::NotAuthorized)));
                };
                if let Err(error) = service::route_control(
                    request.operation.as_bytes(),
                    account_access(request, &record, false),
                ) {
                    return Ok(Err(refusal(error)));
                }
                let removing = request.operation == "removeAccount";
                if self.teardowns.contains_key(&key) {
                    return Ok(
                        if !removing && record.authentication() == Authentication::Erasing {
                            Ok(Start::Join(key))
                        } else {
                            Err(refusal(Failure::Overloaded))
                        },
                    );
                }
                if changing {
                    return Ok(Err(refusal(Failure::Overloaded)));
                }
                if !self.link_work.enabled || self.ownership.is_none() {
                    return Ok(Err(refusal(Failure::UnsupportedOperation)));
                }
                let kind = if removing {
                    record.removing = true;
                    record.enabled = false;
                    record.forgets_settings |= forgets;
                    record.edit(
                        store,
                        &[
                            ("isEnabled", json!(false)),
                            ("isRemoving", json!(true)),
                            ("forgetsSettings", json!(record.forgets_settings)),
                        ],
                    )?;
                    Kind::Removal
                } else {
                    match account_recovery::authentication_action(
                        record.authentication(),
                        request.operation == "signOutAccount",
                        record.removing,
                        false,
                    ) {
                        AuthenticationAction::BeginErasure => {
                            begin_erasure(store, &record)?;
                            Kind::Authentication
                        }
                        AuthenticationAction::ResumeErasure => Kind::Authentication,
                        AuthenticationAction::RestartRuntime if !record.enabled => {
                            return Ok(Ok(Start::Summary(account_summary(
                                store,
                                &record,
                                self.account_databases.get(&key),
                            ))));
                        }
                        AuthenticationAction::AlreadyRequired => {
                            return Ok(Ok(Start::Summary(account_summary(
                                store,
                                &record,
                                self.account_databases.get(&key),
                            ))));
                        }
                        AuthenticationAction::RestartRuntime => Kind::Restart,
                        AuthenticationAction::CleanupPending => {
                            return Ok(Err(refusal(Failure::AccountCleanupPending)));
                        }
                        AuthenticationAction::Overloaded => {
                            return Ok(Err(refusal(Failure::Overloaded)));
                        }
                        AuthenticationAction::Unsupported => {
                            return Ok(Err(refusal(Failure::UnsupportedOperation)));
                        }
                    }
                };
                Ok(Ok(Start::Run(Teardown { record, kind })))
            })
            .map_err(storage_failure)?
    }

    pub(super) fn recover_teardowns(&mut self) -> Result<Vec<Teardown>, Error> {
        self.registry.read(|store| {
            Ok(accounts(store)?
                .into_values()
                .filter_map(|record| {
                    let kind = match account_recovery::restore(
                        record.authentication(),
                        record.enabled,
                        record.removing,
                    ) {
                        Restore::Remove => Kind::Removal,
                        Restore::EraseAuthentication => Kind::Authentication,
                        _ => return None,
                    };
                    Some(Teardown { record, kind })
                })
                .collect())
        })
    }
}

fn begin_erasure(store: &mut crate::storage::Storage<'_>, record: &Record) -> Result<(), Error> {
    record.edit(store, &[("authenticationState", json!("erasing"))])
}

impl Teardown {
    pub(super) fn key(&self) -> String {
        identity(&self.record.id)
    }

    pub(super) async fn run(self, host: &RefCell<ControlHost>) -> Outcome {
        let plan = match self.kind {
            Kind::Authentication => Cleanup::Authentication,
            Kind::Removal => Cleanup::Removal {
                forget_settings: self.record.forgets_settings,
            },
            Kind::Restart => {
                execution::account_effect(host, AccountEffect::Drain(&self.record.id)).await?;
                return self.summary(host);
            }
        };
        for step in plan.steps() {
            self.check(host)?;
            match step {
                CleanupStep::CommitRemovalIntent | CleanupStep::ConfirmAuthenticationIntent => (),
                CleanupStep::DrainRuntime => {
                    execution::account_effect(host, AccountEffect::Drain(&self.record.id)).await?
                }
                CleanupStep::FinishLinks => execution::cancel_related(host, &self.record).await?,
                CleanupStep::RetireCredentials => {
                    execution::account_effect(
                        host,
                        AccountEffect::Erase(&self.record.id, &self.record.credential_generation),
                    )
                    .await?
                }
                CleanupStep::EraseTransfers => {
                    self.erase_transfers(host).await?;
                }
                CleanupStep::EraseProjection => {
                    host.borrow_mut().account_databases.remove(&self.key());
                    self.erase_folder(host, "service").await?;
                }
                CleanupStep::ForgetSettings => {
                    execution::account_effect(
                        host,
                        AccountEffect::ForgetPreferences(&self.record.self_id),
                    )
                    .await?;
                    self.check(host)?;
                    host.borrow_mut()
                        .registry
                        .write(|store| {
                            store.forget_registry_policy(
                                self.record.principal.as_bytes(),
                                self.record.self_id.as_bytes(),
                            )
                        })
                        .map_err(|_| pending())?;
                }
                CleanupStep::RequireSignIn => {
                    let mut host = host.borrow_mut();
                    host.registry
                        .write(|store| {
                            let record = accounts(store)?
                                .remove(&self.key())
                                .ok_or(Error::StaleAccount)?;
                            if !self.matches(&record) {
                                return Err(Error::StaleAccount);
                            }
                            record.edit(store, &[("authenticationState", json!("required"))])
                        })
                        .map_err(|_| pending())?;
                }
                CleanupStep::CompleteRemoval => {
                    let entry = RegistryAccount {
                        id: self.record.id.as_bytes(),
                        principal: self.record.principal.as_bytes(),
                        identity: self.record.self_id.as_bytes(),
                    };
                    host.borrow_mut()
                        .registry
                        .write(|store| {
                            store.remove_registry_account(entry.id, Some(&entry), equivalent_bytes)
                        })
                        .map_err(|_| pending())?;
                }
            }
        }
        match self.kind {
            Kind::Removal => Ok(json!({})),
            _ => self.summary(host),
        }
    }

    fn matches(&self, current: &Record) -> bool {
        equivalent(&current.revision, &self.record.revision)
            && equivalent(
                &current.credential_generation,
                &self.record.credential_generation,
            )
            && match self.kind {
                Kind::Removal => current.removing,
                Kind::Authentication => {
                    !current.removing && current.authentication() == Authentication::Erasing
                }
                Kind::Restart => {
                    !current.removing && current.authentication() == Authentication::Available
                }
            }
    }

    fn check(&self, host: &RefCell<ControlHost>) -> Result<(), OperationFailure> {
        let mut host = host.borrow_mut();
        if !host.link_work.enabled {
            return Err(refusal(Failure::Overloaded));
        }
        let current = host
            .registry
            .read(|store| Ok(accounts(store)?.remove(&self.key())))
            .map_err(storage_failure)?;
        if !current.is_some_and(|record| self.matches(&record)) {
            return Err(refusal(Failure::StaleAccount));
        }
        Ok(())
    }

    fn summary(&self, host: &RefCell<ControlHost>) -> Outcome {
        let mut host = host.borrow_mut();
        let owner = &mut *host;
        owner
            .registry
            .read(|store| {
                let current = accounts(store)?.remove(&self.key()).ok_or(Error::Invalid)?;
                Ok(account_summary(
                    store,
                    &current,
                    owner.account_databases.get(&self.key()),
                ))
            })
            .map_err(storage_failure)
    }

    async fn erase_transfers(&self, host: &RefCell<ControlHost>) -> Result<(), OperationFailure> {
        host.borrow_mut().finish_account_transfers(&self.key())?;
        self.erase_folder(host, "transfers").await
    }

    async fn erase_folder(
        &self,
        host: &RefCell<ControlHost>,
        area: &'static str,
    ) -> Result<(), OperationFailure> {
        if !(1..=120).contains(&self.record.id.len()) {
            return Err(pending());
        }
        let owner = host.borrow().ownership.clone().ok_or_else(pending)?;
        let account = URL_SAFE.encode(self.record.id.as_bytes());
        tokio::task::spawn_blocking(move || {
            let root = owner.directory.join(area);
            if !owned_directory(&root)? {
                return Ok(());
            }
            let path = root.join(account);
            if owned_directory(&path)? {
                fs::remove_dir_all(path)?;
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| pending())?
        .map_err(|_| pending())
    }
}

fn owned_directory(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x0400 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if !metadata.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(true)
}

fn pending() -> OperationFailure {
    refusal(Failure::AccountCleanupPending)
}
fn invalid() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}
