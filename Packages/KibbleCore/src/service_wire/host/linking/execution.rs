use super::{Intent, failure, fresh_id, intents, link_id, owned_intent, *};
use crate::{
    link::{Advance, Cleanup, CleanupStep, Restore},
    service_wire::host::records::save_account,
};
use core::cell::RefCell;
use tokio::sync::{oneshot, watch};

pub(in crate::service_wire::host) type Outcome = Result<Value, OperationFailure>;

pub(in crate::service_wire::host) struct Active {
    pub cancel: watch::Sender<bool>,
    pub outcome: watch::Receiver<Option<Outcome>>,
}

#[derive(Default)]
pub(in crate::service_wire::host) struct Broker {
    pub enabled: bool,
    pub active: BTreeMap<String, Active>,
    next_capture: Option<DateTime<Utc>>,
    holds: BTreeMap<String, String>,
    pending: BTreeMap<String, Pending>,
}

struct Pending {
    packet: Option<CustodyWork>,
    reply: oneshot::Sender<CustodyReport>,
}

#[derive(Serialize)]
pub struct CustodyWork {
    ticket: String,
    #[serde(flatten)]
    action: Action,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Action {
    Verify {
        intent: Intent,
    },
    Install {
        intent: Intent,
    },
    DiscardStaging {
        intent: Intent,
    },
    DrainProvider {
        account: String,
    },
    EraseGeneration {
        account: String,
        generation: String,
    },
    ForgetPreferences {
        #[serde(rename = "selfID")]
        self_id: String,
    },
}

#[derive(Deserialize)]
pub struct CustodyReport {
    pub ticket: String,
    pub succeeded: bool,
    verified: Option<Verified>,
}

#[derive(Deserialize)]
struct Verified {
    #[serde(rename = "selfID")]
    self_id: String,
    label: String,
}

impl Broker {
    pub fn claim(
        &mut self,
        id: String,
        cancel: bool,
    ) -> (
        watch::Receiver<bool>,
        watch::Sender<Option<Outcome>>,
        watch::Receiver<Option<Outcome>>,
    ) {
        let (request, cancellation) = watch::channel(cancel);
        let (response, outcome) = watch::channel(None);
        self.active.insert(
            id,
            Active {
                cancel: request,
                outcome: outcome.clone(),
            },
        );
        (cancellation, response, outcome)
    }
    pub fn take(&mut self) -> Option<CustodyWork> {
        self.pending
            .values_mut()
            .find_map(|work| work.packet.take())
    }

    pub fn report(&mut self, result: CustodyReport) -> bool {
        if self
            .pending
            .get(&result.ticket)
            .is_none_or(|item| item.packet.is_some())
        {
            return false;
        }
        self.pending
            .remove(&result.ticket)
            .is_some_and(|item| item.reply.send(result).is_ok())
    }

    pub fn close(&mut self) {
        self.enabled = false;
        self.pending.clear();
    }

    pub fn holds_account(&self, key: &str) -> bool {
        self.holds.contains_key(key)
    }

    pub fn note_capture_expiry(&mut self, expires: DateTime<Utc>) {
        self.next_capture = Some(
            self.next_capture
                .map_or(expires, |current| current.min(expires)),
        );
    }

    pub fn finished(&mut self, id: &str) {
        self.active.remove(id);
        self.holds.retain(|_, owner| owner != id);
    }

    fn hold(&mut self, account: &str, id: &str) -> Result<(), OperationFailure> {
        let key = identity(account);
        if self.holds.get(&key).is_some_and(|owner| owner != id) {
            return Err(refusal(Failure::Overloaded));
        }
        self.holds.insert(key, id.into());
        Ok(())
    }
}

pub(in crate::service_wire::host) async fn cancel_related(
    host: &RefCell<ControlHost>,
    record: &Record,
) -> Result<(), OperationFailure> {
    let related = host
        .borrow_mut()
        .registry
        .read(|store| {
            Ok(intents(store)?
                .into_iter()
                .filter(|(_, intent)| {
                    !intent.phase().is_terminal()
                        && equivalent(&intent.principal, &record.principal)
                        && (equivalent(&intent.account, &record.id)
                            || intent
                                .target
                                .as_ref()
                                .is_some_and(|id| equivalent(id, &record.id))
                            || intent
                                .resolved
                                .as_ref()
                                .is_some_and(|id| equivalent(id, &record.id))
                            || intent
                                .self_id
                                .as_ref()
                                .is_some_and(|id| equivalent(id, &record.self_id)))
                })
                .map(|(key, _)| key)
                .collect::<Vec<_>>())
        })
        .map_err(link_error)?;
    for key in related {
        let (cancel, response, _) = loop {
            let active = host.borrow().link_work.active.get(&key).map(|job| {
                job.cancel.send_replace(true);
                job.outcome.clone()
            });
            let Some(mut outcome) = active else {
                // Retry the durable phase if the joined attempt stopped before cleanup.
                break host.borrow_mut().link_work.claim(key.clone(), true);
            };
            let _ = outcome.wait_for(Option::is_some).await;
        };
        let result = drive(host, &key, cancel).await;
        host.borrow_mut().link_work.finished(&key);
        response.send_replace(Some(result.clone()));
        result?;
    }
    Ok(())
}

pub(in crate::service_wire::host) enum AccountEffect<'a> {
    Drain(&'a str),
    Erase(&'a str, &'a str),
    ForgetPreferences(&'a str),
}

pub(in crate::service_wire::host) async fn account_effect(
    host: &RefCell<ControlHost>,
    effect: AccountEffect<'_>,
) -> Result<(), OperationFailure> {
    let action = match effect {
        AccountEffect::Drain(account) => Action::DrainProvider {
            account: account.into(),
        },
        AccountEffect::Erase(account, generation) => Action::EraseGeneration {
            account: account.into(),
            generation: generation.into(),
        },
        AccountEffect::ForgetPreferences(self_id) => Action::ForgetPreferences {
            self_id: self_id.into(),
        },
    };
    issue(host, action).await.map(|_| ())
}

async fn issue(
    host: &RefCell<ControlHost>,
    action: Action,
) -> Result<CustodyReport, OperationFailure> {
    let failure = match action {
        Action::Verify { .. } | Action::Install { .. } => Failure::AuthenticationRequired,
        _ => Failure::AccountCleanupPending,
    };
    let (reply, receiver) = oneshot::channel();
    {
        let ticket = fresh_id();
        let mut host = host.borrow_mut();
        let broker = &mut host.link_work;
        if !broker.enabled {
            return Err(refusal(Failure::Overloaded));
        }
        broker.pending.insert(
            ticket.clone(),
            Pending {
                packet: Some(CustodyWork { ticket, action }),
                reply,
            },
        );
    }
    let report = receiver.await.map_err(|_| refusal(Failure::Overloaded))?;
    if report.succeeded {
        Ok(report)
    } else {
        Err(refusal(failure))
    }
}

impl ControlHost {
    pub(in crate::service_wire::host) fn authorize_link_execution(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<(String, Option<Value>), OperationFailure> {
        use crate::service_wire::Version;
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        crate::service::check_availability(
            self.ready,
            request.deadline.is_some_and(|deadline| deadline <= now),
        )
        .map_err(refusal)?;
        accountless(request).map_err(refusal)?;
        let id = link_id(request)?;
        let intent = self
            .registry
            .read(|store| owned_intent(store, id, context))
            .map_err(storage_failure)?
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        let terminal = intent.phase().is_terminal().then(|| intent.summary());
        if terminal.is_none() && !self.link_work.enabled {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        Ok((identity(&intent.id), terminal))
    }

    pub(in crate::service_wire::host) fn resumable_links(
        &mut self,
        now: DateTime<Utc>,
        expired_capture_only: bool,
    ) -> Result<Vec<(String, bool)>, Error> {
        if expired_capture_only
            && self
                .link_work
                .next_capture
                .is_none_or(|deadline| deadline > now)
        {
            return Ok(Vec::new());
        }
        let (pending, deadline) = self.registry.read(|store| {
            let mut pending = Vec::new();
            let mut next: Option<DateTime<Utc>> = None;
            for (id, link) in intents(store)? {
                let phase = link.phase();
                if phase.is_terminal() || expired_capture_only && phase != Phase::PendingCapture {
                    continue;
                }
                let expiry = link.expiry()?;
                if phase == Phase::PendingCapture && expiry > now {
                    next = Some(next.map_or(expiry, |current| current.min(expiry)));
                }
                match phase.restore(expiry <= now) {
                    Restore::Ignore => (),
                    Restore::Resume => pending.push((id, false)),
                    Restore::Cancel => pending.push((id, true)),
                }
            }
            Ok((pending, next))
        })?;
        self.link_work.next_capture = deadline;
        Ok(pending)
    }
}

pub(in crate::service_wire::host) async fn drive(
    host: &RefCell<ControlHost>,
    id: &str,
    cancel: watch::Receiver<bool>,
) -> Outcome {
    let scope = Execution { host, id, cancel };
    loop {
        let intent = scope.intent()?;
        let result = match intent.phase().advance(scope.canceled(), expired(&intent)?) {
            Advance::Return => return Ok(intent.summary()),
            Advance::Unsupported => return Err(refusal(Failure::UnsupportedOperation)),
            Advance::Cancel => return scope.clean(intent, Cleanup::Cancel).await,
            Advance::FinalizeCommit => {
                let has_previous = intent.previous_generation.is_some();
                return scope.clean(intent, Cleanup::Commit { has_previous }).await;
            }
            Advance::FinalizeDuplicate => {
                return scope.clean(intent, Cleanup::Duplicate).await;
            }
            Advance::Verify => {
                let report = issue(
                    scope.host,
                    Action::Verify {
                        intent: intent.clone(),
                    },
                )
                .await;
                if scope.canceled() || expired(&intent)? {
                    continue;
                }
                let verified = report?.verified.ok_or_else(|| failure("invalidResponse"))?;
                scope.verify(intent, verified)
            }
            Advance::Install => scope.install(intent).await,
        };
        match result {
            Err(error) if error.code == "staleAccount" => {
                scope.clean(scope.intent()?, Cleanup::Cancel).await?;
                return Err(error);
            }
            result => result?,
        }
    }
}

struct Execution<'a> {
    host: &'a RefCell<ControlHost>,
    id: &'a str,
    cancel: watch::Receiver<bool>,
}

impl Execution<'_> {
    fn canceled(&self) -> bool {
        *self.cancel.borrow()
    }

    fn intent(&self) -> Result<Intent, OperationFailure> {
        let mut host = self.host.borrow_mut();
        if !host.link_work.enabled {
            return Err(refusal(Failure::Overloaded));
        }
        host.registry
            .read(|store| intents(store)?.remove(self.id).ok_or(Error::Invalid))
            .map_err(storage_failure)
    }

    fn verify(&self, mut intent: Intent, verified: Verified) -> Result<(), OperationFailure> {
        if verified.self_id.is_empty() || verified.self_id.len() > 512 || verified.label.len() > 512
        {
            return Err(failure("invalidResponse"));
        }
        let mut host = self.host.borrow_mut();
        host.registry
            .write(|store| {
                let records = accounts(store)?;
                if let Some(target) = &intent.target {
                    let record = records.get(&identity(target)).ok_or(Error::StaleAccount)?;
                    if !equivalent(&record.self_id, &verified.self_id) {
                        return Ok(Err(failure("wrongIdentity")));
                    }
                    match_target(&intent, record)?;
                }
                intent.self_id = Some(verified.self_id);
                intent.label = verified.label;
                set_phase(store, &mut intent, "verified")?;
                Ok(Ok(()))
            })
            .map_err(link_error)?
    }

    async fn install(&self, mut intent: Intent) -> Result<(), OperationFailure> {
        if !self.prepare_install(&mut intent)? {
            return Ok(());
        }
        if intent.target.is_some() {
            let result = account_effect(self.host, AccountEffect::Drain(&intent.account)).await;
            if self.canceled() || expired(&intent)? {
                return Ok(());
            }
            result?;
        }
        let result = issue(
            self.host,
            Action::Install {
                intent: intent.clone(),
            },
        )
        .await;
        if self.canceled() || expired(&intent)? {
            return Ok(());
        }
        result?;
        self.commit_install(&mut intent)
    }

    fn prepare_install(&self, intent: &mut Intent) -> Result<bool, OperationFailure> {
        let mut host = self.host.borrow_mut();
        let key = identity(&intent.account);
        if host.disabling.contains_key(&key) || host.teardowns.contains_key(&key) {
            return Err(refusal(Failure::Overloaded));
        }
        host.link_work.hold(&intent.account, self.id)?;
        host.registry
            .write(|store| {
                let records = accounts(store)?;
                verify_install(store, &records, intent)?;
                if duplicate(store, &records, intent)? {
                    return Ok(false);
                }
                set_phase(store, intent, "installing")?;
                Ok(true)
            })
            .map_err(link_error)
    }

    fn commit_install(&self, intent: &mut Intent) -> Result<(), OperationFailure> {
        self.host.borrow_mut().registry.write(|store| {
            let records = accounts(store)?;
            let member = verify_install(store, &records, intent)?;
            if duplicate(store, &records, intent)? {
                return Ok(());
            }
            let revision = fresh_id();
            if let Some(target) = &intent.target {
                let record = records.get(&identity(target)).ok_or(Error::StaleAccount)?;
                record.edit(store, &[("credentialGeneration", json!(intent.generation)),
                    ("authenticationState", Value::Null), ("revision", json!(revision))])?;
            } else {
                let position = records.values().filter_map(|account| account.position).max().unwrap_or(-1)
                    .checked_add(1).ok_or(Error::Overloaded)?;
                let account = json!({"id":intent.account,"principalID":intent.principal,"selfID":member,
                    "label":intent.label,"isEnabled":true,"credentialGeneration":intent.generation,
                    "isRemoving":false,"revision":revision,"position":position});
                save_account(store, &intent.account, &intent.principal, &member, &account, false)?;
            }
            set_phase(store, intent, "committed")
        }).map_err(link_error)
    }

    async fn clean(&self, mut intent: Intent, cleanup: Cleanup) -> Outcome {
        for step in cleanup.steps() {
            match step {
                CleanupStep::SaveCanceling => self.change_phase(&mut intent, "canceling")?,
                CleanupStep::DiscardStaging => {
                    issue(
                        self.host,
                        Action::DiscardStaging {
                            intent: intent.clone(),
                        },
                    )
                    .await?;
                }
                CleanupStep::EraseCandidate => {
                    self.erase(&intent, intent.generation.clone()).await?
                }
                CleanupStep::ErasePrevious => {
                    let previous = intent
                        .previous_generation
                        .clone()
                        .ok_or_else(|| failure("invalidResponse"))?;
                    self.erase(&intent, previous).await?;
                }
                CleanupStep::SaveCanceled => self.change_phase(&mut intent, "canceled")?,
                CleanupStep::SaveCompleted => self.change_phase(&mut intent, "completed")?,
                CleanupStep::SaveAlreadyConnected => {
                    self.change_phase(&mut intent, "alreadyConnected")?
                }
            }
        }
        Ok(intent.summary())
    }

    async fn erase(&self, intent: &Intent, retired: String) -> Result<(), OperationFailure> {
        let safe = self
            .host
            .borrow_mut()
            .registry
            .read(|store| {
                Ok(accounts(store)?
                    .get(&identity(&intent.account))
                    .is_none_or(|account| !equivalent(&account.credential_generation, &retired)))
            })
            .map_err(link_error)?;
        if !safe {
            return Err(failure("revisionConflict"));
        }
        account_effect(self.host, AccountEffect::Erase(&intent.account, &retired)).await?;
        Ok(())
    }

    fn change_phase(
        &self,
        intent: &mut Intent,
        phase: &'static str,
    ) -> Result<(), OperationFailure> {
        self.host
            .borrow_mut()
            .registry
            .write(|store| set_phase(store, intent, phase))
            .map_err(link_error)
    }
}

fn expired(intent: &Intent) -> Result<bool, OperationFailure> {
    intent
        .expiry()
        .map(|expires| expires <= crate::service_wire::host::runtime::now())
        .map_err(storage_failure)
}

fn set_phase(
    store: &mut Storage<'_>,
    intent: &mut Intent,
    phase: &'static str,
) -> Result<(), Error> {
    let previous = core::mem::replace(&mut intent.phase, phase.into());
    intent.save(store, |record| {
        let saved: Intent = serde_json::from_slice(record).map_err(|_| Error::Codec)?;
        if saved.generation != intent.generation || saved.phase != previous {
            return Err(Error::Conflict);
        }
        Ok(())
    })
}

fn match_target(intent: &Intent, record: &Record) -> Result<(), Error> {
    if !equivalent(&record.id, &intent.account)
        || record.removing
        || !equivalent(&record.principal, &intent.principal)
    {
        return Err(Error::StaleAccount);
    }
    if !matches!(
        record.authentication(),
        Authentication::Available | Authentication::Required
    ) || !intent
        .previous_generation
        .as_ref()
        .is_some_and(|value| equivalent(value, &record.credential_generation))
    {
        return Err(Error::RevisionConflict);
    }
    Ok(())
}

fn verify_install(
    store: &Storage<'_>,
    records: &BTreeMap<String, Record>,
    intent: &Intent,
) -> Result<String, Error> {
    let member = intent.self_id.as_ref().ok_or(Error::Invalid)?;
    let revision = intent
        .removal_revision
        .as_ref()
        .map(|revision| revision.parse::<i64>())
        .transpose()
        .map_err(|_| Error::Codec)?
        .unwrap_or(0);
    store.validate_registry_link(intent.principal.as_bytes(), member.as_bytes(), revision)?;
    if let Some(id) = &intent.target {
        let record = records.get(&identity(id)).ok_or(Error::StaleAccount)?;
        match_target(intent, record)?;
        if !equivalent(&record.self_id, member) {
            return Err(Error::RevisionConflict);
        }
    } else if records.contains_key(&identity(&intent.account)) {
        return Err(Error::Conflict);
    }
    Ok(member.clone())
}

fn duplicate(
    store: &mut Storage<'_>,
    records: &BTreeMap<String, Record>,
    intent: &mut Intent,
) -> Result<bool, Error> {
    let Some(member) = &intent.self_id else {
        return Err(Error::Invalid);
    };
    if intent.target.is_some() {
        return Ok(false);
    }
    let existing = records.values().find(|record| {
        equivalent(&record.principal, &intent.principal) && equivalent(member, &record.self_id)
    });
    let Some(existing) = existing else {
        return Ok(false);
    };
    intent.resolved = Some(existing.id.clone());
    set_phase(store, intent, "duplicate")?;
    Ok(true)
}

fn link_error(error: Error) -> OperationFailure {
    match error {
        Error::StaleAccount => refusal(Failure::StaleAccount),
        Error::RevisionConflict => failure("revisionConflict"),
        _ => storage_failure(error),
    }
}
