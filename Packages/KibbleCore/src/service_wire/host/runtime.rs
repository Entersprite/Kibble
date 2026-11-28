//! A process-owned executor for the embedded service. It creates SQLite and
//! runs provider futures on one thread so no connection crosses executors.

mod requests;
pub use super::linking::execution::{CustodyReport, CustodyWork};
pub use requests::{PendingBinaryRequest, PendingRequest, RequestContext};

use super::{
    ControlHost, HostOpenError, ProviderHandle, ProviderIngressError,
    provider::{
        commands::scoped::MutationLanes,
        google::{
            device_activity::{ActivityLink, DeviceActivity, INTERVAL},
            history::HistoryReads,
            history_refill::Queue as HistoryRefill,
            own_status::OwnState,
            presence::PresencePolling,
            profiles::{Discovery, Queue as ProfileQueue},
            search::Anchors as SearchAnchors,
            subscription_event,
            typing::Typing,
        },
        provider_account,
        query::PendingQuery,
    },
    records::{accounts, disconnected_capabilities, equivalent, identity},
};
use crate::{
    channel_http::{ActivitySource, ChannelSignals, CookieStore, WebChannelHttp},
    storage::Error as StorageError,
};
use chrono::{DateTime, Utc};
use core::cell::RefCell;
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    rc::Rc,
    string::{String, ToString},
    sync::{Arc, Weak, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
    vec::Vec,
};
use tokio::{
    runtime::Builder,
    sync::{Semaphore, mpsc as queue, watch},
    task::{JoinHandle, JoinSet, LocalSet, spawn_local},
};

const MAILBOX_CAPACITY: usize = 64;

#[derive(Debug)]
pub enum Error {
    Open(HostOpenError),
    Executor(io::Error),
    Provider(ProviderIngressError),
    Transport(crate::channel_http::Error),
    Closed,
    Busy,
}

/// Only the mailbox crosses threads. Each job and result owns its data.
pub struct EmbeddedHost {
    mailbox: Option<queue::Sender<Job>>,
    thread: Option<thread::JoinHandle<()>>,
    requests: Arc<Semaphore>,
}

type Work = Box<dyn FnOnce(&mut Owner) + Send>;

enum Job {
    Run(Work),
    Stop(String, mpsc::SyncSender<()>),
}

impl EmbeddedHost {
    pub fn open(directory: PathBuf, instance: String) -> Result<Self, Error> {
        Self::open_owner(directory, Some(instance))
    }

    pub fn open_installation(directory: PathBuf) -> Result<Self, Error> {
        Self::open_owner(directory, None)
    }

    fn open_owner(directory: PathBuf, instance: Option<String>) -> Result<Self, Error> {
        let (mailbox, receive) = queue::channel(MAILBOX_CAPACITY);
        let (ready, opened) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("kibble-service".into())
            .spawn(move || run(directory, instance, receive, ready))
            .map_err(Error::Executor)?;
        let host = Self {
            mailbox: Some(mailbox),
            thread: Some(thread),
            requests: Arc::new(Semaphore::new(MAILBOX_CAPACITY)),
        };
        opened.recv().map_err(|_| Error::Closed)??;
        Ok(host)
    }

    /// Run one synchronous service operation on the provider executor. Use
    /// an owned frame and context. The operation must not wait on this host.
    pub fn control<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut ControlHost) -> T + Send + 'static,
    ) -> Result<T, Error> {
        self.call(move |owner| f(&mut owner.host.borrow_mut()))
    }

    pub fn start_google(
        &self,
        start: GoogleStart,
        cookies: impl CookieStore + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            let transport = WebChannelHttp::google(start.account_index, &start.user_agent)
                .map_err(Error::Transport)?;
            owner.start(
                start,
                transport,
                cookies,
                INTERVAL,
                BackgroundWork {
                    presence: Some(INTERVAL),
                    profiles: true,
                    history: true,
                },
            )
        })?
    }

    pub fn stop_google(&self, account: String) -> Result<(), Error> {
        let (reply, receive) = mpsc::sync_channel(1);
        self.send(Job::Stop(account, reply))?;
        receive.recv().map_err(|_| Error::Closed)
    }

    pub fn enable_account_custody(&self) -> Result<(), Error> {
        self.call(|owner| {
            if !owner.host.borrow().link_work.enabled {
                owner.host.borrow_mut().link_work.enabled = true;
                owner.restore_teardowns();
                owner.restore_links(false);
            }
        })
    }

    pub fn next_custody_work(&self) -> Result<Option<CustodyWork>, Error> {
        self.control(|host| host.link_work.take())
    }

    pub fn report_custody_work(&self, report: CustodyReport) -> Result<bool, Error> {
        self.control(move |host| host.link_work.report(report))
    }

    /// Trusted embedding metadata for credential preparation. Startup itself
    /// rechecks the current registry revision before accepting any cookies.
    pub fn google_start_targets(&self) -> Result<Vec<GoogleStartTarget>, Error> {
        self.call(|owner| {
            use crate::account_recovery::{Restore, restore};
            let mut host = owner.host.borrow_mut();
            let records = host
                .registry
                .read(accounts)
                .map_err(|error| Error::Provider(error.into()))?;
            Ok(records
                .into_iter()
                .filter(|(key, record)| {
                    restore(record.authentication(), record.enabled, record.removing)
                        == Restore::Start
                        && owner.can_prepare_google(&host, key)
                })
                .map(|(_, record)| GoogleStartTarget {
                    account: record.id,
                    revision: record.revision,
                    self_id: record.self_id,
                    credential_generation: record.credential_generation,
                })
                .collect())
        })?
    }

    /// Accept an authentication refusal from the trusted platform bootstrap
    /// only while its credential binding still needs a provider.
    pub fn google_preparation_lost_authentication(
        &self,
        target: GoogleStartTarget,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            let key = identity(&target.account);
            let mut host = owner.host.borrow_mut();
            if !host.link_work.enabled || !owner.can_prepare_google(&host, &key) {
                return Err(Error::Busy);
            }
            let record = provider_account(&mut host.registry, &key).map_err(Error::Provider)?;
            if !equivalent(&record.revision, &target.revision)
                || !equivalent(&record.self_id, &target.self_id)
                || !equivalent(&record.credential_generation, &target.credential_generation)
            {
                return Err(Error::Provider(ProviderIngressError::Inactive));
            }
            host.record_authentication_loss(record)
                .map_err(|error| Error::Provider(error.into()))
        })?
    }

    #[cfg(test)]
    pub(crate) fn start_loopback(
        &self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + Send + 'static,
    ) -> Result<(), Error> {
        self.start_loopback_with_activity_interval(start, transport, cookies, INTERVAL)
    }

    #[cfg(test)]
    pub(crate) fn start_loopback_with_activity_interval(
        &self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + Send + 'static,
        activity_interval: Duration,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            owner.start(
                start,
                transport,
                cookies,
                activity_interval,
                BackgroundWork::default(),
            )
        })?
    }

    #[cfg(test)]
    pub(crate) fn start_loopback_with_presence(
        &self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + Send + 'static,
        interval: Duration,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            owner.start(
                start,
                transport,
                cookies,
                INTERVAL,
                BackgroundWork {
                    presence: Some(interval),
                    ..BackgroundWork::default()
                },
            )
        })?
    }

    #[cfg(test)]
    pub(crate) fn start_loopback_with_profiles(
        &self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            owner.start(
                start,
                transport,
                cookies,
                INTERVAL,
                BackgroundWork {
                    presence: Some(INTERVAL),
                    profiles: true,
                    history: false,
                },
            )
        })?
    }

    #[cfg(test)]
    pub(crate) fn start_loopback_with_refill(
        &self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |owner| {
            owner.start(
                start,
                transport,
                cookies,
                INTERVAL,
                BackgroundWork {
                    history: true,
                    ..BackgroundWork::default()
                },
            )
        })?
    }

    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Owner) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let (reply, receive) = mpsc::sync_channel(1);
        self.send(Job::Run(Box::new(move |owner| {
            let _ = reply.send(f(owner));
        })))?;
        receive.recv().map_err(|_| Error::Closed)
    }

    fn send(&self, job: Job) -> Result<(), Error> {
        self.mailbox
            .as_ref()
            .ok_or(Error::Closed)?
            .try_send(job)
            .map_err(|error| match error {
                queue::error::TrySendError::Full(_) => Error::Busy,
                queue::error::TrySendError::Closed(_) => Error::Closed,
            })
    }
}

impl Drop for EmbeddedHost {
    fn drop(&mut self) {
        self.mailbox = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Bootstrap inputs from the trusted platform port, never a service request.
/// Deliberately lacks Debug because these include live provider credentials.
pub struct GoogleStart {
    pub account: String,
    pub revision: String,
    pub account_index: Option<u32>,
    pub user_agent: String,
    pub api_key: String,
    pub xsrf_token: Option<String>,
    pub punctual_key: Option<String>,
    pub batch: Option<crate::channel_http::BatchContext>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleStartTarget {
    pub account: String,
    pub revision: String,
    #[serde(rename = "selfID")]
    pub self_id: String,
    pub credential_generation: String,
}

struct Owner {
    host: Rc<RefCell<ControlHost>>,
    providers: BTreeMap<String, Running>,
    waiters: JoinSet<()>,
}

struct Running {
    cancel: watch::Sender<bool>,
    task: JoinHandle<()>,
    effects: queue::Sender<requests::ProviderWork>,
}

impl Owner {
    fn can_prepare_google(&self, host: &ControlHost, key: &str) -> bool {
        !host.transition_active(key)
            && self
                .providers
                .get(key)
                .is_none_or(|provider| provider.task.is_finished())
    }

    fn start(
        &mut self,
        mut start: GoogleStart,
        transport: WebChannelHttp,
        cookies: impl CookieStore + 'static,
        activity_interval: Duration,
        background: BackgroundWork,
    ) -> Result<(), Error> {
        let key = identity(&start.account);
        let mut host = self.host.borrow_mut();
        if host.transition_active(&key) {
            return Err(Error::Busy);
        }
        let current = provider_account(&mut host.registry, &key).map_err(Error::Provider)?;
        if !equivalent(&current.revision, &start.revision) {
            return Err(Error::Provider(ProviderIngressError::Inactive));
        }
        if self
            .providers
            .get(&key)
            .is_some_and(|provider| !provider.task.is_finished())
        {
            return Err(Error::Provider(StorageError::Conflict.into()));
        }
        let provider = host.open_provider(&key, now()).map_err(Error::Provider)?;
        let (_, binding) = host.provider_binding(&provider).map_err(Error::Provider)?;
        let (link, connection) = watch::channel(None);
        let (directory_changes, directory_refresh) = watch::channel(());
        let (ping_sender, pings) = watch::channel(None);
        let profiles = background.profiles.then(ProfileQueue::default);
        let history_refill = background.history.then(HistoryRefill::default);
        let own_state = OwnState::default();
        start.batch = start.batch.filter(|batch| batch.is_usable());
        binding.runtime = Some(Status {
            id: uuid::Uuid::new_v4(),
            connection: Connection::Connecting,
            ready: false,
            activity: link,
            profiles: profiles.clone(),
            history_refill: history_refill.clone(),
            rosters: BTreeMap::new(),
            discovered_spaces: BTreeSet::new(),
            histories: HistoryReads::default(),
            call_sources: Default::default(),
            search_anchors: SearchAnchors::default(),
            directory_read: None,
            directory_completed_at: None,
            directory_changes,
            blocked_changes: Arc::new(tokio::sync::Mutex::new(())),
            own_state: own_state.clone(),
            mutation_lanes: MutationLanes::default(),
            batch_available: start.batch.is_some(),
        });
        let updates = binding.clients.watch_activity();
        let typing = Typing {
            connection: connection.clone(),
            clients: binding.clients.watch_typing(),
        };
        drop(host);
        let (cancel, shutdown) = watch::channel(false);
        let signals = ChannelSignals {
            shutdown,
            reachable: None,
            activity: Some(ActivitySource {
                updates: updates.clone(),
                pings,
                subscription: subscription_event,
            }),
        };
        let generation = Generation {
            host: self.host.clone(),
            provider,
            typing,
            history_refill,
            directory_refresh,
            discovery: profiles.map(|queue| Discovery {
                connection: connection.clone(),
                queue,
            }),
            presence: background.presence.map(|interval| PresencePolling {
                connection: connection.clone(),
                desired: updates.clone(),
                interval,
            }),
            activity: DeviceActivity {
                connection,
                desired: updates,
                pings: ping_sender,
                own_state,
                interval: activity_interval,
            },
        };
        // Admission further limits account work and staging reservations.
        let (effects, receive) = queue::channel(MAILBOX_CAPACITY);
        let task = spawn_local(generation.drive(
            start,
            transport,
            cookies,
            cancel.clone(),
            signals,
            receive,
        ));
        self.providers.insert(
            key,
            Running {
                cancel,
                task,
                effects,
            },
        );
        Ok(())
    }

    async fn stop(&mut self, account: &str) {
        let key = identity(account);
        if let Some(provider) = self.providers.remove(&key) {
            provider.cancel.send_replace(true);
            let _ = provider.task.await;
        }
        let draining = self.host.borrow().disabling.get(&key).cloned();
        if let Some(mut draining) = draining {
            let _ = draining.changed().await;
        }
    }

    async fn shutdown(mut self) {
        self.host.borrow_mut().link_work.close();
        for provider in self.providers.values() {
            provider.cancel.send_replace(true);
        }
        for (_, provider) in self.providers {
            let _ = provider.task.await;
        }
        while self.waiters.join_next().await.is_some() {}
        self.host.borrow_mut().shutdown();
    }
}

struct Generation {
    host: Rc<RefCell<ControlHost>>,
    provider: ProviderHandle,
    activity: DeviceActivity,
    typing: Typing,
    presence: Option<PresencePolling>,
    discovery: Option<Discovery>,
    history_refill: Option<HistoryRefill>,
    directory_refresh: watch::Receiver<()>,
}

#[derive(Default)]
struct BackgroundWork {
    presence: Option<Duration>,
    profiles: bool,
    history: bool,
}

impl Drop for Generation {
    fn drop(&mut self) {
        self.host.borrow_mut().close_provider(&self.provider);
    }
}

fn run(
    directory: PathBuf,
    instance: Option<String>,
    mut receive: queue::Receiver<Job>,
    ready: mpsc::SyncSender<Result<(), Error>>,
) {
    let prepared = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Executor)
        .and_then(|runtime| {
            ControlHost::open_embedded(&directory, instance)
                .map(|host| (runtime, host))
                .map_err(Error::Open)
        });
    let (runtime, host) = match prepared {
        Ok(value) => value,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut owner = Owner {
        host: Rc::new(RefCell::new(host)),
        providers: BTreeMap::new(),
        waiters: JoinSet::new(),
    };
    LocalSet::new().block_on(&runtime, async move {
        let mut maintenance = tokio::time::interval(Duration::from_secs(1));
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                job = receive.recv() => match job {
                    Some(Job::Run(work)) => work(&mut owner),
                    Some(Job::Stop(account, reply)) => {
                        owner.stop(&account).await;
                        let _ = reply.send(());
                    }
                    None => break,
                },
                _ = owner.waiters.join_next(), if !owner.waiters.is_empty() => {},
                _ = maintenance.tick() => {
                    owner.recover_authentication_losses();
                    owner.restore_links(true);
                    let mut host = owner.host.borrow_mut();
                    let _ = host.reap_transfers(now());
                    let instant = Instant::now();
                    for binding in host.account_databases.values_mut() {
                        binding.clients.expire(&mut binding.live, instant);
                    }
                }
            }
        }
        owner.shutdown().await;
    });
}

pub(super) fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Connection {
    Connecting,
    Connected,
    Reconnecting(i64),
}

impl Connection {
    fn value(self) -> Value {
        match self {
            Self::Connecting => json!({"type":"connecting"}),
            Self::Connected => json!({"type":"connected"}),
            Self::Reconnecting(attempt) => json!({"type":"reconnecting","attempt":attempt}),
        }
    }
}

pub(super) struct Status {
    id: uuid::Uuid,
    connection: Connection,
    ready: bool,
    activity: watch::Sender<Option<ActivityLink>>,
    pub(super) profiles: Option<ProfileQueue>,
    pub(super) history_refill: Option<HistoryRefill>,
    pub(super) rosters: BTreeMap<String, Weak<()>>,
    pub(super) discovered_spaces: BTreeSet<String>,
    pub(super) histories: HistoryReads,
    pub(super) call_sources: super::call_sources::Sources,
    pub(super) search_anchors: SearchAnchors,
    pub(super) directory_read: Option<PendingQuery>,
    pub(super) directory_completed_at: Option<DateTime<Utc>>,
    pub(super) directory_changes: watch::Sender<()>,
    pub(super) blocked_changes: Arc<tokio::sync::Mutex<()>>,
    pub(super) own_state: OwnState,
    pub(super) mutation_lanes: MutationLanes,
    batch_available: bool,
}

impl Status {
    pub(super) fn invalidate_directory(&mut self) {
        self.directory_completed_at = None;
        self.directory_changes.send_replace(());
    }

    pub(super) fn supports_mark_read(&self) -> bool {
        self.ready
    }

    pub(super) fn supports_batch(&self) -> bool {
        self.batch_available
    }

    pub(super) fn generation_id(&self) -> uuid::Uuid {
        self.id
    }

    pub(in crate::service_wire::host) fn can_dispatch(&self) -> bool {
        self.connection == Connection::Connected
    }

    pub(super) fn channel_changes(&self) -> watch::Receiver<Option<ActivityLink>> {
        self.activity.subscribe()
    }

    pub(super) fn summary(&self, mut value: Value) -> Value {
        value["runtimeID"] = json!(self.id.to_string());
        value["connection"] = self.connection.value();
        value["isReady"] = json!(self.ready);
        value["capabilities"] = self.capabilities();
        value
    }

    pub(super) fn capabilities(&self) -> Value {
        let mut capabilities = disconnected_capabilities();
        if !self.ready {
            return capabilities;
        }
        for capability in [
            "canSendMessages",
            "canEditMessages",
            "canDeleteMessages",
            "canReact",
            "canMention",
            "canMentionNonMembers",
            "canSendTypingState",
            "receivesTypingState",
            "receivesReadReceipts",
            "supportsThreads",
            "needsThreadUnreadClearBeforeRead",
            "canSetStatus",
            "canSetNotificationLevel",
            "canMarkRead",
            "canMarkUnread",
            "canHideConversations",
            "canBlockConversations",
            "canLeaveConversations",
            "canCreateConversations",
            "canOpenDirectConversations",
            "canBrowseSpaces",
            "canReadConversationDetails",
            "canFetchAttachments",
            "canDownloadFiles",
            "canSendAttachments",
        ] {
            capabilities[capability] = json!(true);
        }
        capabilities["canDeleteConversations"] = json!(self.batch_available);
        capabilities["maximumAttachmentBytes"] =
            json!(super::provider::google::attachment::MAXIMUM_BYTES);
        capabilities["needsMentionBackfill"] = json!(self.history_refill.is_some());
        capabilities["internalLinkHosts"] = json!(["chat.google.com"]);
        capabilities["extendedFlags"] = json!([
            "blockedPeople",
            "callDiscovery",
            "callHistory",
            "cardActions",
            "conversationEmail",
            "conversationMute",
            "conversationPreview",
            "formattedMessages",
            "forwardMessages",
            "messagePins",
            "quotedMessages",
            "scheduledMessages",
            "scheduleAttachments",
            "scheduleForwards",
            "scheduleSavedDraft",
            "sendScheduledMessageNow",
            "sendSavedDraft",
            "sendSavedDraftWithAttachments",
            "starredMessages",
            "syncedDraftReads",
            "syncedDraftWrites"
        ]);
        if self.supports_batch() {
            capabilities["canSearchMessages"] = json!(true);
            capabilities["messageSearchFilters"] = json!([
                "from",
                "conversation",
                "olderThan",
                "newerThan",
                "hasFile",
                "hasLink",
                "mentionsMe",
                "newestFirst"
            ]);
            if let Some(flags) = capabilities["extendedFlags"].as_array_mut() {
                flags.push(json!("conversationWebhooks"));
                flags.push(json!("conversationApps"));
                flags.push(json!("blockedConversations"));
            }
        }
        capabilities
    }
}

impl ControlHost {
    pub(super) fn suspend_activity(
        &mut self,
        provider: &ProviderHandle,
    ) -> Result<(), ProviderIngressError> {
        let (_, binding) = self.provider_binding(provider)?;
        if let Some(status) = &binding.runtime {
            if status.activity.borrow().is_some() {
                binding.clients.retain_typing(|_| false);
            }
            status.activity.send_replace(None);
        }
        Ok(())
    }

    pub(super) fn runtime_connection(
        &mut self,
        provider: &ProviderHandle,
        connection: Connection,
        activity: Option<ActivityLink>,
        now: DateTime<Utc>,
    ) -> Result<(), ProviderIngressError> {
        let (_, binding) = self.provider_binding(provider)?;
        let Some(status) = binding.runtime.as_ref() else {
            return Ok(());
        };
        if status.connection == connection {
            status.activity.send_replace(activity);
            return Ok(());
        }
        if activity.is_none() {
            if status.activity.borrow().is_some() {
                binding.clients.retain_typing(|_| false);
            }
            status.activity.send_replace(None);
        }
        let event = serde_json::to_vec(
            &json!({"type":"connectionStateChanged","state":connection.value()}),
        )
        .map_err(|_| StorageError::Codec)?;
        let id = std::format!("runtime-state:{}:{}", status.id, uuid::Uuid::new_v4());
        let checkpoint = self.provider_checkpoint(provider)?;
        self.commit_provider(
            provider,
            &super::ProviderDelivery {
                id: &id,
                events: &[&event],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now,
        )?;
        let status = self
            .account_databases
            .get_mut(&provider.account)
            .and_then(|binding| binding.runtime.as_mut())
            .ok_or(ProviderIngressError::Inactive)?;
        status.connection = connection;
        status.ready |= connection == Connection::Connected;
        if activity.is_some() {
            status.activity.send_replace(activity);
        }
        Ok(())
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::{service_wire::RegistryLinkHistory, storage::Database};

    #[tokio::test]
    async fn explicit_stop_joins_the_account_disable_drain() {
        let mut registry = Database::open(c":memory:").unwrap();
        registry
            .write(|store| store.initialize_registry(&mut RegistryLinkHistory::default()))
            .unwrap();
        let mut host = ControlHost::from_registry(registry, "fixture".into(), None).unwrap();
        let (finished, pending) = watch::channel(());
        host.disabling.insert("account".into(), pending);
        let mut owner = Owner {
            host: Rc::new(RefCell::new(host)),
            providers: BTreeMap::new(),
            waiters: JoinSet::new(),
        };
        let mut stop = core::pin::pin!(owner.stop("account"));
        let mut context = core::task::Context::from_waker(core::task::Waker::noop());
        assert!(core::future::Future::poll(stop.as_mut(), &mut context).is_pending());
        finished.send_replace(());
        stop.await;
    }
}
