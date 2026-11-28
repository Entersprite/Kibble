//! Native control endpoint for a local or hosted transport. Session authority
//! and database bindings are supplied by the host independently of wire bytes.

#[cfg(feature = "service-runtime")]
pub mod call_driver;
mod call_history;
#[cfg(feature = "service-runtime")]
mod call_sources;
mod clients;
#[cfg(feature = "provider-http")]
mod download;
mod journal;
mod lifecycle;
mod linking;
mod live;
mod notifications;
pub use notifications::{
    NotificationDelivery, NotificationPoll, NotificationTarget, NotificationVisibility,
};
mod ownership;
mod policy;
mod projection;
mod provider;
mod records;
#[cfg(feature = "service-runtime")]
pub mod runtime;
mod settings;
#[cfg(feature = "service-runtime")]
mod teardown;
#[cfg(feature = "service-runtime")]
mod typing;
#[cfg(feature = "provider-http")]
mod upload;
#[cfg(feature = "service-host-ffi")]
pub(crate) use download::MAXIMUM_BINARY_HEADER_BYTES;
#[cfg(feature = "provider-http")]
pub use download::{BinaryReply, DownloadDispatch, TransferCancellation};
pub use live::{LiveEventPoll, LiveEventStream};
pub use provider::commands::{CommandDispatch, CommandOutcome, MessageCommand, RequestStart};
#[cfg(feature = "service-runtime")]
pub use provider::google::directory_query::DirectoryRequest;
#[cfg(feature = "service-runtime")]
pub use provider::google::history::HistoryRequest;
#[cfg(feature = "service-runtime")]
pub use provider::google::label_requests::MessageLabelRequest;
#[cfg(feature = "service-runtime")]
pub use provider::google::roster::RosterRequest;
#[cfg(feature = "service-runtime")]
pub use provider::google::stars::StarPageRequest;
#[cfg(feature = "service-runtime")]
pub use provider::google::thread_follow::ThreadFollowRequest;
#[cfg(feature = "service-runtime")]
pub use provider::query::QueryWait;
#[cfg(feature = "provider-http")]
pub use provider::{
    GoogleAttachmentDownload, GoogleAttachmentError, GoogleDownloadError, GoogleLiveError,
    GoogleLiveSession, GoogleRecoveryError, GoogleRecoveryTarget, GoogleStagedUpload,
    GoogleStartupError, GoogleSubmitError,
};
pub use provider::{
    GoogleMessageRead, GoogleMessageReadback, GoogleReadError, ProviderCommit, ProviderDelivery,
    ProviderHandle, ProviderIngressError,
};
#[cfg(feature = "service-runtime")]
pub use typing::PolicyTypingWait;
#[cfg(feature = "provider-http")]
pub use upload::{UploadAdmission, UploadDispatch, UploadWait};

use super::{
    Header, Operation, OperationFailure, ReplyResult, Request, Response, Version, WireError, encode,
};
use crate::service::{
    self, AccountAccess, AccountState, Authentication, ControlRoute, Failure, MAXIMUM_FRAME_BYTES,
};
use crate::storage::{Database, Error as StorageError, Storage};
use crate::{account_watch, event_page};
use chrono::{DateTime, Utc};
use journal::ReadEvents;
use linking::pending_links;
use records::{Record, account_summaries, accounts, equivalent, identity};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    io,
    path::Path,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};

/// The transport establishes these grants. The wire codec never decodes them.
#[derive(Clone, Copy)]
pub struct Session<'a> {
    pub principal: &'a str,
    pub device: &'a str,
    pub session: &'a str,
    pub account_grants: &'a [&'a str],
    pub all_accounts: bool,
    pub can_link: bool,
}

impl Session<'_> {
    fn allows_account(self, account: &str) -> bool {
        self.all_accounts
            || self
                .account_grants
                .iter()
                .any(|grant| equivalent(grant, account))
    }
}

/// An outer framing or watch failure. Control-operation failures are encoded
/// into a correlated reply after successfully decoding the request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointError {
    Decode(WireError),
    Encode(WireError),
    Refused(Failure),
    AttachmentExpired,
    FrameTooLarge,
    Storage,
}

#[derive(Debug)]
pub enum HostOpenError {
    OwnerBusy,
    Io(io::Error),
    Storage(StorageError),
}

/// Owns the native control endpoint. Writes, including provider ingestion,
/// require the service-directory ownership lease.
pub struct ControlHost {
    registry: Database,
    account_databases: BTreeMap<String, Binding>,
    instance_id: String,
    ready: bool,
    ownership: Option<Arc<ownership::Ownership>>,
    notifications: notifications::Broker,
    #[cfg(feature = "service-runtime")]
    disabling: BTreeMap<String, tokio::sync::watch::Receiver<()>>,
    #[cfg(feature = "service-runtime")]
    link_work: linking::execution::Broker,
    #[cfg(feature = "service-runtime")]
    calls: call_driver::Broker,
    #[cfg(feature = "service-runtime")]
    teardowns: BTreeMap<String, tokio::sync::watch::Receiver<Option<linking::execution::Outcome>>>,
    #[cfg(feature = "service-runtime")]
    authentication_losses: BTreeMap<String, teardown::Teardown>,
    #[cfg(feature = "provider-http")]
    downloads: download::Downloads,
    #[cfg(feature = "provider-http")]
    uploads: upload::Uploads,
    #[cfg(feature = "provider-http")]
    spools_recovered: bool,
}

struct Binding {
    database: Database,
    revision: String,
    provider: Option<u64>,
    clients: clients::Clients,
    live: live::LiveEvents,
    commands: Vec<Weak<()>>,
    own_forwards: provider::google::OwnForwards,
    #[cfg(feature = "service-runtime")]
    runtime: Option<runtime::Status>,
}

impl Binding {
    fn close_provider(&mut self) {
        self.provider = None;
        self.clients = clients::Clients::default();
        self.live.close();
        self.commands.clear();
        self.own_forwards = provider::google::OwnForwards::default();
        #[cfg(feature = "service-runtime")]
        {
            self.runtime = None;
        }
    }
}

impl ControlHost {
    pub fn open(registry_path: &CStr, instance_id: String) -> Result<Self, StorageError> {
        Self::from_registry(Database::open_read_only(registry_path)?, instance_id, None)
    }

    /// Takes the same `service.lock` lease as the embedded service, then opens
    /// the existing `registry.sqlite` in that directory. This entry point
    /// never initializes a new registry.
    pub fn open_writable(directory: &Path, instance_id: String) -> Result<Self, HostOpenError> {
        Self::open_owned(directory, Some(instance_id), false)
    }

    #[cfg(feature = "service-runtime")]
    fn open_embedded(directory: &Path, instance_id: Option<String>) -> Result<Self, HostOpenError> {
        if instance_id.is_none() {
            std::fs::create_dir_all(directory).map_err(HostOpenError::Io)?;
        }
        Self::open_owned(directory, instance_id, true)
    }

    fn open_owned(
        directory: &Path,
        instance_id: Option<String>,
        migrate: bool,
    ) -> Result<Self, HostOpenError> {
        let directory = directory.canonicalize().map_err(HostOpenError::Io)?;
        let path = directory.join("registry.sqlite");
        let path = path
            .to_str()
            .and_then(|text| CString::new(text).ok())
            .ok_or_else(|| {
                HostOpenError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid registry path",
                ))
            })?;
        let ownership = ownership::acquire(directory)?;
        let instance_id = match instance_id {
            Some(instance_id) => instance_id,
            None => ownership::installation_identity(&ownership.directory)?,
        };
        let mut registry =
            Database::open_service_writer(&path, migrate).map_err(HostOpenError::Storage)?;
        if migrate {
            registry
                .write(|store| {
                    store.initialize_registry(&mut super::RegistryLinkHistory::default())
                })
                .map_err(HostOpenError::Storage)?;
        }
        Self::from_registry(registry, instance_id, Some(Arc::new(ownership)))
            .map_err(HostOpenError::Storage)
    }

    fn from_registry(
        mut registry: Database,
        instance_id: String,
        ownership: Option<Arc<ownership::Ownership>>,
    ) -> Result<Self, StorageError> {
        registry.read(|storage| {
            // Validate the existing registry with the same persisted record decoder.
            accounts(storage).map(|_| ())
        })?;
        Ok(Self {
            registry,
            account_databases: BTreeMap::new(),
            instance_id,
            ready: true,
            ownership,
            notifications: Default::default(),
            #[cfg(feature = "service-runtime")]
            disabling: Default::default(),
            #[cfg(feature = "service-runtime")]
            link_work: Default::default(),
            #[cfg(feature = "service-runtime")]
            calls: Default::default(),
            #[cfg(feature = "service-runtime")]
            teardowns: Default::default(),
            #[cfg(feature = "service-runtime")]
            authentication_losses: Default::default(),
            #[cfg(feature = "provider-http")]
            downloads: download::Downloads::default(),
            #[cfg(feature = "provider-http")]
            uploads: upload::Uploads::default(),
            #[cfg(feature = "provider-http")]
            spools_recovered: false,
        })
    }

    /// The caller supplies the binding and location, never an operation payload.
    pub fn bind_account(&mut self, id: &str, path: &CStr) -> Result<(), StorageError> {
        let key = identity(id);
        if self.account_databases.contains_key(&key) {
            return Err(StorageError::Conflict);
        }
        let record = self
            .registry
            .read(accounts)?
            .remove(&key)
            .ok_or(StorageError::Invalid)?;
        let mut database = Database::open_read_only(path)?;
        database.read(|storage| journal::checkpoint(storage, &record.id).map(|_| ()))?;
        self.account_databases.insert(
            key,
            Binding {
                database,
                revision: record.revision,
                provider: None,
                clients: clients::Clients::default(),
                live: live::LiveEvents::default(),
                commands: Vec::new(),
                own_forwards: provider::google::OwnForwards::default(),
                #[cfg(feature = "service-runtime")]
                runtime: None,
            },
        );
        Ok(())
    }

    pub fn shutdown(&mut self) {
        self.ready = false;
        #[cfg(feature = "provider-http")]
        self.downloads.retire_all();
        #[cfg(feature = "provider-http")]
        self.uploads.retire_all();
        self.unregister_notifications();
        self.account_databases.clear();
        self.ownership = None;
    }

    pub fn handle(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let request = decode(bytes)?;
        #[cfg(feature = "service-runtime")]
        if typing::is_policy_write(&request) {
            return match self.start_policy_update(request, context, now)? {
                RequestStart::Reply(frame) => Ok(frame),
                RequestStart::WaitTypingPolicy(wait) => wait.withhold(),
                _ => unreachable!("a policy update cannot dispatch a request"),
            };
        }
        let result = self.execute(&request, context, now);
        encode_reply(request.header, result)
    }

    /// The first complete account snapshot for a watch. A transport can call
    /// the same method again after a change and coalesce pending frames.
    pub fn account_snapshot(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let request = decode(bytes)?;
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(EndpointError::Refused)?;
        if request.operation != "watchAccounts" {
            return Err(EndpointError::Refused(Failure::UnsupportedOperation));
        }
        accountless(&request).map_err(EndpointError::Refused)?;
        service::check_availability(self.ready, request.deadline.is_some_and(|date| date <= now))
            .map_err(EndpointError::Refused)?;
        let (accounts, links) = self
            .registry
            .read(|storage| {
                Ok((
                    account_summaries(storage, context, &self.account_databases)?,
                    pending_links(storage, context)?,
                ))
            })
            .map_err(|_| EndpointError::Storage)?;
        let accounts = encode(&Value::Array(accounts)).map_err(EndpointError::Encode)?;
        let links = encode(&Value::Array(links)).map_err(EndpointError::Encode)?;
        let mut bytes = Vec::new();
        if !account_watch::write_snapshot(&accounts, &links, |part| bytes.extend_from_slice(part)) {
            return Err(EndpointError::FrameTooLarge);
        }
        Ok(bytes)
    }

    /// Produces the initial subscription page. Reissue with the last applied
    /// cursor to pull subsequent committed pages.
    pub fn event_page(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let request = self.event_request(bytes, context, now)?;
        let page = initial_events(request.binding, &request.account, &request.payload, context)?;
        let bytes = encode_event_page(&page)?;
        #[cfg(feature = "service-runtime")]
        if page.snapshot.is_some() {
            request
                .binding
                .request_client_replay(context, request.payload.attachment.as_deref());
        }
        Ok(bytes)
    }

    /// Opens a bounded stream for a provider owned by this host. Registration
    /// and the initial page run serially with provider commits.
    pub fn open_live_events(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<LiveEventStream, EndpointError> {
        let request = self.event_request(bytes, context, now)?;
        if request.binding.provider.is_none() {
            return Err(EndpointError::Refused(Failure::Overloaded));
        }
        let page = initial_events(request.binding, &request.account, &request.payload, context)?;
        let stream = request
            .binding
            .live
            .open(encode_event_page(&page)?, request.attachment)?;
        #[cfg(feature = "service-runtime")]
        if page.snapshot.is_some() {
            request
                .binding
                .request_client_replay(context, request.payload.attachment.as_deref());
        }
        Ok(stream)
    }

    fn event_request(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<EventRequest<'_>, EndpointError> {
        let request = decode(bytes)?;
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(EndpointError::Refused)?;
        service::check_availability(true, request.deadline.is_some_and(|date| date <= now))
            .map_err(EndpointError::Refused)?;
        if request.operation != "readEvents" {
            return Err(EndpointError::Refused(Failure::UnsupportedOperation));
        }
        let id = request
            .header
            .account_id
            .as_deref()
            .ok_or(EndpointError::Refused(Failure::AccountRequired))?;
        let payload = ReadEvents::decode(&request.payload).map_err(EndpointError::Decode)?;
        let key = identity(id);
        let ready = self.ready;
        let records = self
            .registry
            .read(accounts)
            .map_err(|_| EndpointError::Storage)?;
        let record = records.get(&key).filter(|record| record.visible(context));
        let binding =
            record.and_then(|record| matching_binding(&mut self.account_databases, &key, record));
        let access = record.map_or(AccountAccess::Unauthorized, |record| {
            account_access(
                &request,
                record,
                binding.is_some() && record.authentication() == Authentication::Available,
            )
        });
        service::admit_stream(ready, access).map_err(EndpointError::Refused)?;
        let (Some(record), Some(binding)) = (record, binding) else {
            return Err(EndpointError::Storage);
        };
        let attachment = binding.stream_attachment(payload.attachment.as_deref(), context)?;
        Ok(EventRequest {
            account: record.id.clone(),
            binding,
            payload,
            attachment,
        })
    }

    fn execute(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        #[cfg(feature = "provider-http")]
        if request.operation == "getDownloadTransfer" {
            return self.download_status(request, context, now);
        }
        #[cfg(feature = "provider-http")]
        if request.operation == "getUploadTransfer" {
            return self.upload_status(request, context, now);
        }
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        service::check_availability(self.ready, request.deadline.is_some_and(|date| date <= now))
            .map_err(refusal)?;
        let operation = request.operation.as_bytes();
        let route = match service::route_control(operation, AccountAccess::Missing) {
            Err(Failure::AccountRequired) if request.header.account_id.is_some() => {
                return self.account_control(request, context, now);
            }
            selected => selected.map_err(refusal)?,
        };
        self.global_control(route, request, context, now)
    }

    fn global_control(
        &mut self,
        route: ControlRoute,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        match route {
            ControlRoute::Metadata if request.operation == "getServiceInfo" => {
                accountless(request).map_err(refusal)?;
                Ok(json!({"instanceID": self.instance_id}))
            }
            ControlRoute::Metadata if !context.all_accounts => Err(refusal(Failure::NotAuthorized)),
            ControlRoute::Metadata => self.default_policy(request, context.principal, now),
            ControlRoute::ListAccounts => {
                accountless(request).map_err(refusal)?;
                self.registry
                    .read(|storage| account_summaries(storage, context, &self.account_databases))
                    .map(Value::Array)
                    .map_err(|_| provider_failure())
            }
            ControlRoute::ReorderAccounts => self.reorder_accounts(request, context),
            ControlRoute::ListAccountLinks => {
                accountless(request).map_err(refusal)?;
                if !context.can_link {
                    return Err(refusal(Failure::NotAuthorized));
                }
                self.registry
                    .read(|storage| pending_links(storage, context))
                    .map(Value::Array)
                    .map_err(|_| provider_failure())
            }
            ControlRoute::AccountLink => self.account_link(request, context, now),
            _ => Err(refusal(Failure::UnsupportedOperation)),
        }
    }

    fn account_control(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        let id = request
            .header
            .account_id
            .as_deref()
            .ok_or_else(|| refusal(Failure::AccountRequired))?;
        let key = identity(id);
        if matches!(
            request.operation.as_str(),
            "getAccountPolicy" | "setAccountPolicy"
        ) {
            return self.account_policy(request, context, &key);
        }
        let records = self
            .registry
            .read(accounts)
            .map_err(|_| provider_failure())?;
        let record = records
            .get(&key)
            .filter(|record| record.visible(context))
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        #[cfg(feature = "service-runtime")]
        let changing = self.transition_active(&key);
        let binding = matching_binding(&mut self.account_databases, &key, record);
        let cached = matches!(
            request.operation.as_str(),
            "getProjectionCheckpoint" | "readEvents" | "readCallHistory"
        );
        let client = matches!(
            request.operation.as_str(),
            "attachAccountClient" | "detachAccountClient" | "sendHint"
        );
        let running = binding
            .as_ref()
            .is_some_and(|binding| cached || client && binding.provider.is_some());
        let access = account_access(request, record, running);
        #[cfg(feature = "service-runtime")]
        let access = match access {
            AccountAccess::Authorized(mut state) => {
                state.changing = changing;
                AccountAccess::Authorized(state)
            }
            access => access,
        };
        let route =
            service::route_control(request.operation.as_bytes(), access).map_err(refusal)?;
        match route {
            ControlRoute::GetOperation => operation(binding, &request.payload),
            ControlRoute::Runtime if client => binding
                .ok_or_else(provider_failure)?
                .client_operation(request, context, now, |database, conversation| {
                    let rules = policy::PrivacyRules::read(
                        &mut self.registry,
                        record,
                        policy::Privacy::Typing,
                    )?;
                    if database
                        .read(|storage| rules.permits(storage, conversation))
                        .map_err(|_| provider_failure())?
                    {
                        Ok(())
                    } else {
                        Err(OperationFailure {
                            code: "privacyDenied".into(),
                            details: None,
                        })
                    }
                }),
            ControlRoute::Runtime if cached => {
                let binding = binding.ok_or_else(provider_failure)?;
                if request.operation == "readCallHistory" {
                    let query = call_history::Query::decode(&request.payload)?;
                    return binding
                        .database
                        .read(|storage| query.read(storage))
                        .map_err(|_| provider_failure());
                }
                if request.operation == "getProjectionCheckpoint" {
                    if !request.payload.is_object() {
                        return Err(provider_failure());
                    }
                    let cursor = binding
                        .database
                        .read(|storage| journal::checkpoint(storage, &record.id))
                        .map_err(|_| provider_failure())?;
                    return Ok(json!({
                        "accountID": cursor.account_id,
                        "streamID": cursor.stream_id,
                        "sequence": cursor.sequence.to_string()
                    }));
                }
                let read = ReadEvents::decode(&request.payload).map_err(|_| provider_failure())?;
                let selected = binding
                    .selected_conversation(context, read.attachment.as_deref())
                    .map(String::from);
                let frame_limit = if selected.is_some() {
                    let envelope = encode_reply(request.header.clone(), Ok(Value::Null))
                        .map_err(|_| provider_failure())?
                        .len()
                        .saturating_sub(b"null".len());
                    MAXIMUM_FRAME_BYTES.saturating_sub(envelope)
                } else {
                    MAXIMUM_FRAME_BYTES
                };
                let page = binding
                    .database
                    .read(|storage| {
                        journal::page(
                            storage,
                            &record.id,
                            read.cursor.as_ref(),
                            read.limit,
                            binding.provider.is_some(),
                            selected.as_deref(),
                            frame_limit,
                        )
                    })
                    .map_err(|_| provider_failure())?;
                let bytes = page.encode().map_err(|_| provider_failure())?;
                let reply = serde_json::from_slice(&bytes).map_err(|_| provider_failure())?;
                #[cfg(feature = "service-runtime")]
                if page.snapshot.is_some() {
                    binding.request_client_replay(context, read.attachment.as_deref());
                }
                Ok(reply)
            }
            _ => Err(refusal(Failure::UnsupportedOperation)),
        }
    }

    fn default_policy(
        &mut self,
        request: &Request,
        principal: &str,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        accountless(request).map_err(refusal)?;
        match request.operation.as_str() {
            "getDefaultPolicy" => self
                .registry
                .read(|storage| policy::read_default(storage, principal))
                .map_err(policy::storage_failure),
            "setDefaultPolicy" if self.ownership.is_some() => {
                let change = policy::Change::defaults(&request.payload, now)?;
                self.registry
                    .write(|storage| {
                        change.write(storage, policy::defaults(principal))?;
                        policy::read_default(storage, principal)
                    })
                    .map_err(policy::storage_failure)
            }
            _ => Err(refusal(Failure::UnsupportedOperation)),
        }
    }

    fn account_policy(
        &mut self,
        request: &Request,
        context: Session<'_>,
        key: &str,
    ) -> Result<Value, OperationFailure> {
        let get = request.operation == "getAccountPolicy";
        if get || self.ownership.is_none() {
            return self
                .registry
                .read(|storage| {
                    let record = match policy_account(storage, request, context, key)? {
                        Ok(record) => record,
                        Err(error) => return Ok(Err(error)),
                    };
                    if get {
                        Ok(Ok(policy::read_personal(storage, &record)?))
                    } else {
                        Ok(Err(refusal(Failure::UnsupportedOperation)))
                    }
                })
                .map_err(policy::storage_failure)?;
        }
        self.registry
            .write(|storage| {
                let record = match policy_account(storage, request, context, key)? {
                    Ok(record) => record,
                    Err(error) => return Ok(Err(error)),
                };
                let change = match policy::Change::personal(&request.payload) {
                    Ok(change) => change,
                    Err(error) => return Ok(Err(error)),
                };
                change.write(storage, policy::personal(&record))?;
                Ok(Ok(policy::read_personal(storage, &record)?))
            })
            .map_err(policy::storage_failure)?
    }
}

struct EventRequest<'a> {
    account: String,
    binding: &'a mut Binding,
    payload: ReadEvents,
    attachment: Option<Arc<clients::Lease>>,
}

fn policy_account(
    storage: &Storage<'_>,
    request: &Request,
    context: Session<'_>,
    key: &str,
) -> Result<Result<Record, OperationFailure>, StorageError> {
    let Some(record) = accounts(storage)?
        .remove(key)
        .filter(|record| record.visible(context))
    else {
        return Ok(Err(refusal(Failure::NotAuthorized)));
    };
    let route = service::route_control(
        request.operation.as_bytes(),
        account_access(request, &record, false),
    );
    Ok(match route {
        Ok(ControlRoute::Policy) => Ok(record),
        Ok(_) => Err(refusal(Failure::UnsupportedOperation)),
        Err(failure) => Err(refusal(failure)),
    })
}

fn initial_events(
    binding: &mut Binding,
    account: &str,
    payload: &ReadEvents,
    context: Session<'_>,
) -> Result<super::EventPage, EndpointError> {
    let selected = binding
        .selected_conversation(context, payload.attachment.as_deref())
        .map(String::from);
    binding
        .database
        .read(|storage| {
            journal::page(
                storage,
                account,
                payload.cursor.as_ref(),
                crate::journal::MAXIMUM_EVENTS,
                binding.provider.is_some(),
                selected.as_deref(),
                MAXIMUM_FRAME_BYTES,
            )
        })
        .map_err(|_| EndpointError::Storage)
}

fn encode_event_page(page: &super::EventPage) -> Result<Vec<u8>, EndpointError> {
    page.encode().map_err(|error| match error {
        event_page::Error::FrameTooLarge => EndpointError::FrameTooLarge,
        event_page::Error::InvalidPayload => EndpointError::Encode(WireError::InvalidValue),
    })
}

fn matching_binding<'a>(
    databases: &'a mut BTreeMap<String, Binding>,
    key: &str,
    record: &Record,
) -> Option<&'a mut Binding> {
    databases
        .get_mut(key)
        .filter(|binding| equivalent(&binding.revision, &record.revision))
}

fn account_access(request: &Request, record: &Record, running: bool) -> AccountAccess {
    AccountAccess::Authorized(AccountState {
        revision_matches: request
            .header
            .account_revision
            .as_deref()
            .is_some_and(|revision| equivalent(revision, &record.revision)),
        removing: record.removing,
        enabled: record.enabled,
        changing: false,
        running,
        authentication: record.authentication(),
    })
}

fn operation(binding: Option<&mut Binding>, payload: &Value) -> Result<Value, OperationFailure> {
    let id = payload
        .get("operationID")
        .and_then(Value::as_str)
        .ok_or_else(provider_failure)?;
    let missing = || OperationFailure {
        code: "operationUnknown".into(),
        details: None,
    };
    let operation = binding
        .ok_or_else(missing)?
        .database
        .read(|storage| {
            let mut operation = None;
            storage.operation(id.as_bytes(), |bytes| {
                operation = Some(Operation::decode(bytes).map_err(|_| StorageError::Codec)?);
                Ok(())
            })?;
            Ok(operation)
        })
        .map_err(|_| provider_failure())?
        .ok_or_else(missing)?;
    operation.into_value().map_err(|_| provider_failure())
}

fn decode(bytes: &[u8]) -> Result<Request, EndpointError> {
    if bytes.len() > MAXIMUM_FRAME_BYTES {
        return Err(EndpointError::FrameTooLarge);
    }
    Request::decode(bytes).map_err(EndpointError::Decode)
}

fn accountless(request: &Request) -> Result<(), Failure> {
    if request.header.account_id.is_some() || request.header.account_revision.is_some() {
        Err(Failure::NotAuthorized)
    } else {
        Ok(())
    }
}

fn encode_reply(
    header: Header,
    result: Result<Value, OperationFailure>,
) -> Result<Vec<u8>, EndpointError> {
    let result = match result {
        Ok(value) => ReplyResult::Success(value),
        Err(failure) => ReplyResult::Failure {
            code: failure.code,
            details: failure.details,
        },
    };
    Response { header, result }
        .encode()
        .map_err(EndpointError::Encode)
}

fn refusal(failure: Failure) -> OperationFailure {
    OperationFailure {
        code: failure.wire_code().into(),
        details: None,
    }
}

fn provider_failure() -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(
            json!({"type": "unknown", "message": "The account operation could not be completed."}),
        ),
    }
}
