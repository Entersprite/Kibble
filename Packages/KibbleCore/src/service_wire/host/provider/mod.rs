//! In-process, trusted provider ingress. Nothing in the client request dispatcher
//! can create a handle or inject a provider delivery.

mod activity;
pub mod commands;
mod events;
mod fields;
mod forward;
pub(super) mod google;
#[cfg(feature = "service-runtime")]
mod ledger;
mod media;
mod message;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod query;

use super::{
    Binding, ControlHost, journal, live,
    records::{Record, accounts, equivalent, identity},
};
use crate::{
    event_page,
    provider_batch::{self, Checkpoints},
    service::Authentication,
    service_wire::{DeliveredEvent, EventPage, OperationRecovery},
    storage::{
        Database, Error, Limits, ProjectionState, ProviderBatch, Storage, accepts_message_version,
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use chrono::{DateTime, Utc};
use events::PlannedEvent;
#[cfg(feature = "provider-http")]
pub use google::{
    GoogleAttachmentDownload, GoogleAttachmentError, GoogleDownloadError, GoogleLiveError,
    GoogleLiveSession, GoogleRecoveryError, GoogleRecoveryTarget, GoogleStagedUpload,
    GoogleStartupError, GoogleSubmitError,
};
pub use google::{GoogleMessageRead, GoogleMessageReadback, GoogleReadError};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    ffi::CString,
    string::{String, ToString},
    sync::atomic::{AtomicU64, Ordering},
    vec::Vec,
};

const JOURNAL_RETENTION: i64 = 4096;
pub(super) const LIMITS: Limits = Limits {
    maximum_age: 7.0 * 24.0 * 3600.0,
    journal_bytes: 16 * 1024 * 1024,
    operation_count: 16_384,
    operation_bytes: 64 * 1024 * 1024,
    legacy_operation_count: 1024,
};
static NEXT_PROVIDER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct ProviderHandle {
    pub(super) account: String,
    pub(super) ticket: u64,
    #[cfg(feature = "provider-http")]
    live: core::sync::atomic::AtomicBool,
}

impl ProviderHandle {
    fn new(account: String, ticket: u64) -> Self {
        Self {
            account,
            ticket,
            #[cfg(feature = "provider-http")]
            live: core::sync::atomic::AtomicBool::new(false),
        }
    }
}

pub struct ProviderDelivery<'a> {
    pub id: &'a str,
    /// Ordered canonical ChatEvent frames. The provider owner reconciles an
    /// incomplete directory result before submitting its replacement event.
    pub events: &'a [&'a [u8]],
    pub previous_checkpoint: Option<&'a [u8]>,
    pub checkpoint: Option<&'a [u8]>,
    pub is_live: bool,
}

#[derive(Debug)]
pub struct ProviderCommit {
    /// The live page for publication. An exact retry produces an empty page.
    pub page: Vec<u8>,
    pub replayed: bool,
    has_events: bool,
    #[cfg(feature = "service-runtime")]
    directory_invalidated: bool,
    #[cfg(feature = "service-runtime")]
    call_recipients_changed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderIngressError {
    Storage(Error),
    Inactive,
    AuthenticationLost,
    UnsupportedEvent,
}

impl From<Error> for ProviderIngressError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}

impl ControlHost {
    #[cfg(all(test, feature = "service-runtime"))]
    pub(crate) fn commit_loopback_events(
        &mut self,
        account: &str,
        id: &str,
        events: &[&[u8]],
        now: DateTime<Utc>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        let key = identity(account);
        let ticket = self
            .account_databases
            .get(&key)
            .and_then(|binding| binding.provider)
            .ok_or(ProviderIngressError::Inactive)?;
        let provider = ProviderHandle::new(key, ticket);
        let checkpoint = self.provider_checkpoint(&provider)?;
        self.commit_provider(
            &provider,
            &ProviderDelivery {
                id,
                events,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now,
        )
    }

    /// Starts one provider for an enabled registry binding in the held
    /// service directory. Only that handle can append to the account cache.
    pub fn open_provider(
        &mut self,
        account: &str,
        now: DateTime<Utc>,
    ) -> Result<ProviderHandle, ProviderIngressError> {
        let owner = self
            .ownership
            .as_ref()
            .filter(|_| self.ready)
            .ok_or(ProviderIngressError::Inactive)?;
        let key = identity(account);
        let record = provider_account(&mut self.registry, &key)?;
        if self.account_databases.get(&key).is_some_and(|binding| {
            binding.provider.is_some() && equivalent(&binding.revision, &record.revision)
        }) {
            return Err(Error::Conflict.into());
        }
        if !(1..=120).contains(&record.id.len()) {
            return Err(Error::Invalid.into());
        }
        let stores = owner.directory.join("service");
        let account = stores.join(URL_SAFE.encode(record.id.as_bytes()));
        for directory in [&stores, &account] {
            match std::fs::create_dir(directory) {
                Ok(()) => (),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && std::fs::symlink_metadata(directory)
                            .is_ok_and(|metadata| metadata.is_dir()) => {}
                Err(_) => return Err(Error::Invalid.into()),
            }
        }
        let path = account.join("service.sqlite");
        let path = path
            .to_str()
            .and_then(|text| CString::new(text).ok())
            .ok_or(Error::Invalid)?;
        let ticket = NEXT_PROVIDER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| Error::Overloaded)?;
        let mut database = Database::open_service_writer(&path, true)?;
        database.write(|storage| {
            let proposed_stream = uuid::Uuid::new_v4().to_string();
            if storage
                .initialize_account_database(proposed_stream.as_bytes())?
                .rebuild_media
            {
                media::rebuild(storage, seconds(now))?;
            }
            if let Some(device) = self.notifications.device() {
                storage.initialize_notifications(device.as_bytes())?;
            }
            storage.recover_operations(&mut OperationRecovery::default())?;
            storage.prune(LIMITS, seconds(now))?;
            storage.write_projection_state(ProjectionState::ClearEphemeral {
                idle: br#"{"type":"idle"}"#,
            })
        })?;
        #[cfg(feature = "provider-http")]
        if let Some(previous) = self
            .account_databases
            .get(&key)
            .and_then(|binding| binding.provider)
        {
            self.downloads.retire_provider(previous);
            self.uploads.retire_provider(previous);
        }
        self.account_databases.insert(
            key.clone(),
            Binding {
                database,
                revision: record.revision,
                provider: Some(ticket),
                clients: super::clients::Clients::default(),
                live: live::LiveEvents::default(),
                commands: Vec::new(),
                own_forwards: google::OwnForwards::default(),
                #[cfg(feature = "service-runtime")]
                runtime: None,
            },
        );
        self.notifications.retire(&key);
        Ok(ProviderHandle::new(key, ticket))
    }

    pub fn close_provider(&mut self, handle: &ProviderHandle) {
        if let Some(binding) = self.account_databases.get_mut(&handle.account) {
            if binding.provider == Some(handle.ticket) {
                binding.close_provider();
                #[cfg(feature = "service-runtime")]
                self.calls.retire(handle);
                self.notifications.retire(&handle.account);
                #[cfg(feature = "provider-http")]
                self.downloads.retire_provider(handle.ticket);
                #[cfg(feature = "provider-http")]
                self.uploads.retire_provider(handle.ticket);
            }
        }
    }

    pub(super) fn lose_provider_authentication(&mut self, handle: &ProviderHandle) {
        #[cfg(feature = "service-runtime")]
        if let Ok((record, _)) = self.provider_binding(handle) {
            let _ = self.record_authentication_loss(record);
        }
        self.close_provider(handle);
    }

    pub fn provider_checkpoint(
        &mut self,
        handle: &ProviderHandle,
    ) -> Result<Option<Vec<u8>>, ProviderIngressError> {
        let (_, binding) = self.provider_binding(handle)?;
        binding
            .database
            .read(|storage| {
                let mut checkpoint = None;
                storage.provider_checkpoint(|bytes| {
                    checkpoint = Some(bytes.to_vec());
                    Ok(())
                })?;
                Ok(checkpoint)
            })
            .map_err(Into::into)
    }

    /// Success is the acknowledgement boundary. The local SQLite transaction
    /// applies projection, media, notification outbox, journal and checkpoint
    /// before any page is returned to a transport.
    pub fn commit_provider(
        &mut self,
        handle: &ProviderHandle,
        delivery: &ProviderDelivery<'_>,
        now: DateTime<Utc>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        self.commit_provider_with(handle, delivery, now, |_| Ok(()))
    }

    fn commit_provider_with(
        &mut self,
        handle: &ProviderHandle,
        delivery: &ProviderDelivery<'_>,
        now: DateTime<Utc>,
        finish: impl FnOnce(&mut Storage<'_>) -> Result<(), Error>,
    ) -> Result<ProviderCommit, ProviderIngressError> {
        let tracks_notifications = self.notifications.device().is_some();
        let (record, binding) = self.provider_binding(handle)?;
        let events = match prepare(delivery, &record.self_id) {
            Err(ProviderIngressError::AuthenticationLost) => {
                self.lose_provider_authentication(handle);
                return Err(ProviderIngressError::AuthenticationLost);
            }
            result => result?,
        };
        #[cfg(feature = "service-runtime")]
        let profiles = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.profiles.as_ref());
        #[cfg(feature = "service-runtime")]
        let mut candidates = BTreeSet::new();
        #[cfg(feature = "service-runtime")]
        let refill = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.history_refill.as_ref());
        #[cfg(feature = "service-runtime")]
        let mut demand = google::history_refill::Demand::default();
        let (committed, notification_pending) = binding.database.write(|storage| {
            let before = tracks_notifications
                .then(|| storage.notification_sequence())
                .transpose()?;
            let committed = commit(
                storage,
                &record.id,
                delivery,
                events,
                seconds(now),
                #[cfg(feature = "service-runtime")]
                profiles.is_some().then_some(&mut candidates),
                #[cfg(feature = "service-runtime")]
                refill.is_some().then_some(&mut demand),
            )?;
            finish(storage)?;
            let notification_pending = match before {
                Some(before) => storage.notification_sequence()? > before,
                None => false,
            };
            Ok((committed, notification_pending))
        })?;
        #[cfg(feature = "service-runtime")]
        if let Some(profiles) = profiles {
            profiles.enqueue(candidates);
        }
        #[cfg(feature = "service-runtime")]
        if let Some(refill) = refill {
            refill.enqueue(demand);
        }
        #[cfg(feature = "service-runtime")]
        if committed.directory_invalidated {
            if let Some(runtime) = &mut binding.runtime {
                runtime.invalidate_directory();
            }
        }
        #[cfg(feature = "service-runtime")]
        if committed.call_recipients_changed {
            if let Some(runtime) = &mut binding.runtime {
                // The commit is durable. An unsuccessful derived read retries on the next call-state request.
                let _ = binding.database.read(|storage| {
                    runtime
                        .call_sources
                        .refresh_observed(storage, &record.id, &record.self_id)
                });
            }
        }
        if committed.has_events {
            binding
                .clients
                .expire(&mut binding.live, std::time::Instant::now());
            binding.live.publish(&committed.page);
        }
        if notification_pending {
            self.notifications.wake();
        }
        Ok(committed)
    }

    pub(super) fn provider_binding(
        &mut self,
        handle: &ProviderHandle,
    ) -> Result<(Record, &mut Binding), ProviderIngressError> {
        if !self.ready || self.ownership.is_none() {
            return Err(ProviderIngressError::Inactive);
        }
        let binding = self
            .account_databases
            .get_mut(&handle.account)
            .filter(|binding| binding.provider == Some(handle.ticket))
            .ok_or(ProviderIngressError::Inactive)?;
        match provider_account(&mut self.registry, &handle.account) {
            Ok(record) if equivalent(&record.revision, &binding.revision) => Ok((record, binding)),
            Err(error @ ProviderIngressError::Storage(_)) => Err(error),
            _ => {
                binding.close_provider();
                #[cfg(feature = "service-runtime")]
                self.calls.retire(handle);
                #[cfg(feature = "provider-http")]
                self.downloads.retire_provider(handle.ticket);
                #[cfg(feature = "provider-http")]
                self.uploads.retire_provider(handle.ticket);
                self.notifications.retire(&handle.account);
                Err(ProviderIngressError::Inactive)
            }
        }
    }
}

pub(super) fn provider_account(
    registry: &mut Database,
    key: &str,
) -> Result<Record, ProviderIngressError> {
    registry
        .read(accounts)?
        .remove(key)
        .filter(|record| {
            record.enabled
                && !record.removing
                && record.authentication() == Authentication::Available
        })
        .ok_or(ProviderIngressError::Inactive)
}

fn prepare(
    delivery: &ProviderDelivery<'_>,
    account_member: &str,
) -> Result<Vec<PlannedEvent>, ProviderIngressError> {
    let checkpoints = Checkpoints {
        previous_bytes: delivery.previous_checkpoint.map_or(0, <[u8]>::len),
        next_bytes: delivery.checkpoint.map_or(0, <[u8]>::len),
    };
    if !provider_batch::accepts_storage(delivery.id.len(), delivery.events.len(), checkpoints)
        || !provider_batch::fits_projection(
            delivery
                .events
                .iter()
                .fold(0usize, |used, bytes| used.saturating_add(bytes.len())),
        )
    {
        return Err(Error::FrameTooLarge.into());
    }
    let events = delivery
        .events
        .iter()
        .map(|bytes| PlannedEvent::decode(bytes, account_member))
        .collect::<Result<Vec<_>, _>>()?;
    if !provider_batch::fits_projection(events.iter().map(|event| event.bytes().len()).sum()) {
        return Err(Error::FrameTooLarge.into());
    }
    Ok(events)
}

fn commit(
    storage: &mut Storage<'_>,
    account: &str,
    delivery: &ProviderDelivery<'_>,
    events: Vec<PlannedEvent>,
    now: f64,
    #[cfg(feature = "service-runtime")] mut profiles: Option<&mut BTreeSet<String>>,
    #[cfg(feature = "service-runtime")] mut refill: Option<&mut google::history_refill::Demand>,
) -> Result<ProviderCommit, Error> {
    let batch = ProviderBatch {
        id: delivery.id.as_bytes(),
        previous: delivery.previous_checkpoint,
        checkpoint: delivery.checkpoint,
    };
    let mut checkpoint = journal::checkpoint(storage, account)?;
    let replayed = !storage.check_provider_batch(&batch, fields::equivalent)?;
    let mut items = Vec::new();
    #[cfg(feature = "service-runtime")]
    let mut directory_invalidated = false;
    #[cfg(feature = "service-runtime")]
    let mut call_recipients_changed = false;
    if !replayed {
        let events = canonical_events(storage, events)?;
        let mut known = BTreeSet::new();
        for event in &events {
            if let Some(id) = event.arrival_id()? {
                if storage.current_message_version(id.as_bytes())?.is_some() {
                    known.insert(identity(id));
                }
            }
        }
        let mut projected = Vec::with_capacity(events.len());
        for event in events {
            if event.survives_history_cutoff(storage)? {
                event.project(storage)?;
                projected.push(event);
            }
        }
        for event in projected {
            #[cfg(feature = "service-runtime")]
            {
                directory_invalidated |= event.invalidates_directory();
                call_recipients_changed |= event.changes_call_recipients();
            }
            let fresh = event
                .arrival_id()?
                .is_some_and(|id| known.insert(identity(id)));
            event.effects(storage, now, delivery.is_live && fresh)?;
            #[cfg(feature = "service-runtime")]
            if let Some(candidates) = profiles.as_deref_mut() {
                event.profile_candidates(|id| {
                    candidates.insert(id.into());
                });
            }
            #[cfg(feature = "service-runtime")]
            if let Some(demand) = refill.as_deref_mut() {
                event.history_demand(demand);
            }
            storage.append_journal(
                event.bytes(),
                delivery.is_live,
                JOURNAL_RETENTION,
                LIMITS.maximum_age,
                now,
            )?;
            checkpoint.sequence = checkpoint
                .sequence
                .checked_add(1)
                .ok_or(Error::Overloaded)?;
            items.push(DeliveredEvent {
                cursor: checkpoint.clone(),
                event: event.into_body(),
                is_live_arrival: delivery.is_live,
            });
        }
        storage.commit_provider_checkpoint(&batch)?;
        storage.prune(LIMITS, now)?;
    }
    let has_events = !items.is_empty();
    let page = EventPage {
        checkpoint,
        events: items,
        snapshot: None,
        has_more: false,
    }
    .encode()
    .map_err(|error| match error {
        event_page::Error::FrameTooLarge => Error::FrameTooLarge,
        event_page::Error::InvalidPayload => Error::Codec,
    })?;
    Ok(ProviderCommit {
        #[cfg(feature = "service-runtime")]
        directory_invalidated,
        #[cfg(feature = "service-runtime")]
        call_recipients_changed,
        page,
        replayed,
        has_events,
    })
}

fn canonical_events(
    storage: &Storage<'_>,
    events: Vec<PlannedEvent>,
) -> Result<Vec<PlannedEvent>, Error> {
    let mut versions = BTreeMap::new();
    let mut accepted = Vec::with_capacity(events.len());
    for event in events {
        if let Some((id, incoming)) = event.message_version()? {
            let current = match versions.entry(identity(id)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(storage.current_message_version(id.as_bytes())?)
                }
            };
            if current.is_some_and(|current| !accepts_message_version(current, incoming)) {
                continue;
            }
            *current = Some(incoming);
        }
        accepted.push(event);
    }
    Ok(accepted)
}

pub(super) fn seconds(now: DateTime<Utc>) -> f64 {
    now.timestamp() as f64 + f64::from(now.timestamp_subsec_nanos()) / 1e9
}
