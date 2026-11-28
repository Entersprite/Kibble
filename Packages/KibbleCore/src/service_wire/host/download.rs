pub(super) mod spool;

use super::{
    Binding, ControlHost, EndpointError, OperationFailure, ProviderHandle, RequestStart, Session,
    account_access, decode, encode_reply, matching_binding,
    provider::{
        google::download::{AttachmentGrant, attachment_limit},
        seconds,
    },
    provider_failure,
    records::{accounts, equivalent, identity},
    refusal,
};
use crate::{
    channel_http::{AttachmentRendition, DownloadError, download::CompletedDownload},
    service::{self, Authentication, Failure},
    service_wire::{BinaryChunkError, Header, Request, Version, encode_deadline, value::signed},
    storage::Error,
    transfer::{ChunkBounds, ChunkError, ChunkKind, MAXIMUM_CHUNK_BYTES},
};
use chrono::{DateTime, TimeDelta, Utc};
use core::cell::RefCell;
use serde_json::{Value, json};
use spool::{Spool, SpoolKind};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use tokio::sync::watch;

pub(crate) const MAXIMUM_BINARY_HEADER_BYTES: usize = 64 * 1024;
const MAXIMUM_ACCOUNT_TRANSFERS: usize = 8;
const MAXIMUM_ACCOUNT_BYTES: u64 = 512 * 1024 * 1024;
const MAXIMUM_SERVICE_TRANSFERS: usize = 128;
const MAXIMUM_SERVICE_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const LIFETIME: TimeDelta = TimeDelta::minutes(15);

/// Metadata and body remain separate on the binary transport.
pub struct BinaryReply {
    pub header: Vec<u8>,
    pub body: Vec<u8>,
}

/// A single job issued with the fetching reply. Only its provider can run it.
pub struct DownloadDispatch {
    #[cfg(feature = "service-runtime")]
    header: Header,
    id: String,
    scope: Scope,
    pub(super) spool: Arc<Spool>,
    pub(super) grant: Arc<AttachmentGrant>,
    pub(super) selector: String,
    pub(super) rendition: AttachmentRendition,
    pub(super) maximum: u64,
    pub(super) shutdown: watch::Receiver<bool>,
    // Dropped after the spool reference, including when the executor cancels.
    _drain: watch::Sender<bool>,
}

impl DownloadDispatch {
    pub fn account_id(&self) -> &str {
        &self.scope.account
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.scope.belongs_to(provider)
    }
}

/// An owning cancel waits for its provider effect to release the spool before
/// producing the correlated reply. The executor keeps polling the effect.
pub struct TransferCancellation {
    header: Header,
    drained: watch::Receiver<bool>,
}

impl TransferCancellation {
    pub async fn finish(mut self, host: &RefCell<ControlHost>) -> Result<Vec<u8>, EndpointError> {
        let _ = self.drained.changed().await;
        let mut host = host.try_borrow_mut().map_err(|_| EndpointError::Storage)?;
        let result = host.sweep_transfers().map(|()| json!({}));
        encode_reply(self.header, result)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Scope {
    pub(super) account: String,
    pub(super) generation: u64,
}

impl Scope {
    pub(super) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.generation == provider.ticket && self.account == provider.account
    }

    pub(super) fn active(
        &self,
        binding: Option<&Binding>,
        record: Option<&super::records::Record>,
    ) -> bool {
        binding.zip(record).is_some_and(|(binding, record)| {
            binding.provider == Some(self.generation)
                && equivalent(&binding.revision, &record.revision)
                && record.enabled
                && !record.removing
                && record.authentication() == Authentication::Available
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Owner {
    principal: String,
    device: String,
    session: String,
}

impl From<Session<'_>> for Owner {
    fn from(session: Session<'_>) -> Self {
        Self {
            principal: identity(session.principal),
            device: identity(session.device),
            session: identity(session.session),
        }
    }
}

struct Begin {
    operation: String,
    selector: String,
    rendition: AttachmentRendition,
    requested: u64,
}

impl Begin {
    fn decode(payload: &Value) -> Result<Self, OperationFailure> {
        let operation = text(payload, "operationID")?;
        let requested = signed(&payload["maximumBytes"]).map_err(|_| provider_failure())?;
        if operation.is_empty() || operation.len() > 128 || requested < 0 {
            return Err(failure("invalidRequest"));
        }
        let selector = &payload["selector"];
        let kind = text(selector, "type")?;
        let rendition = match (kind, text(payload, "rendition")?) {
            ("attachment", "file") => AttachmentRendition::File,
            ("attachment", "preview") => AttachmentRendition::Preview,
            ("attachment", "original") => AttachmentRendition::Original,
            _ => return Err(refusal(Failure::UnsupportedOperation)),
        };
        Ok(Self {
            operation: identity(operation),
            selector: text(selector, "id")?.into(),
            rendition,
            requested: requested as u64,
        })
    }

    fn matches(&self, other: &Self) -> bool {
        equivalent(&self.selector, &other.selector)
            && self.rendition == other.rendition
            && self.requested == other.requested
    }
}

enum Phase {
    Fetching,
    Ready { file: File, length: u64 },
    Failed(OperationFailure),
    Retired,
}

struct Slot {
    scope: Scope,
    owner: Owner,
    begin: Begin,
    expires: DateTime<Utc>,
    maximum: u64,
    spool: Arc<Spool>,
    grant: Arc<AttachmentGrant>,
    stop: watch::Sender<bool>,
    drained: watch::Receiver<bool>,
    phase: Phase,
}

impl Slot {
    fn descriptor(&self, id: &str) -> Result<Value, OperationFailure> {
        let mut value = json!({
            "id": id, "expiresAt": encode_deadline(self.expires).map_err(|_| provider_failure())?,
            "chunkSize": MAXIMUM_CHUNK_BYTES, "maximumBytes": self.maximum, "phase": "fetching"
        });
        if let Phase::Ready { length, .. } = &self.phase {
            value["phase"] = json!("ready");
            value["byteSize"] = json!(length);
        }
        Ok(value)
    }

    fn current(&self, binding: &mut Binding, now: DateTime<Utc>) -> Result<(), OperationFailure> {
        if self.expires <= now || matches!(self.phase, Phase::Retired) {
            return Err(failure("transferExpired"));
        }
        if let Phase::Failed(error) = &self.phase {
            return Err(error.clone());
        }
        let current = binding
            .database
            .read(|storage| self.grant.current(storage, seconds(now)))
            .map_err(|_| provider_failure())?;
        if current {
            Ok(())
        } else {
            Err(refusal(Failure::NotAuthorized))
        }
    }

    fn retire(&mut self) {
        self.stop.send_replace(true);
        self.phase = Phase::Retired;
    }
}

#[derive(Default)]
pub(super) struct Downloads {
    slots: BTreeMap<String, Slot>,
}

impl Downloads {
    pub(super) fn sweep(&mut self) -> Result<(), OperationFailure> {
        let mut cleaned = Vec::new();
        let mut failed = false;
        for (id, slot) in &self.slots {
            if matches!(slot.phase, Phase::Retired) && Arc::strong_count(&slot.spool) == 1 {
                if slot.spool.cleanup().is_ok() {
                    cleaned.push(id.clone());
                } else {
                    failed = true;
                }
            }
        }
        for id in cleaned {
            self.slots.remove(&id);
        }
        if failed {
            Err(provider_failure())
        } else {
            Ok(())
        }
    }

    pub(super) fn retire_provider(&mut self, generation: u64) {
        for slot in self
            .slots
            .values_mut()
            .filter(|slot| slot.scope.generation == generation)
        {
            slot.retire();
        }
        // Retain failed cleanup and its reservation for the next maintenance pass.
        let _ = self.sweep();
    }

    pub(super) fn retire_all(&mut self) {
        for slot in self.slots.values_mut() {
            slot.retire();
        }
        let _ = self.sweep();
    }

    fn owned(
        &mut self,
        id: &str,
        scope: &Scope,
        owner: &Owner,
    ) -> Result<&mut Slot, OperationFailure> {
        let slot = self
            .slots
            .get_mut(id)
            .filter(|slot| &slot.scope == scope)
            .ok_or_else(|| failure("transferExpired"))?;
        if &slot.owner != owner {
            return Err(refusal(Failure::NotAuthorized));
        }
        Ok(slot)
    }
}

impl ControlHost {
    pub(super) fn start_download_request(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        let (result, effect) = match self.begin_download(&request, context, now) {
            Ok((descriptor, job)) => (Ok(descriptor), job),
            Err(error) => (Err(error), None),
        };
        let reply = encode_reply(request.header, result)?;
        Ok(match effect {
            Some(dispatch) => RequestStart::Download { reply, dispatch },
            None => RequestStart::Reply(reply),
        })
    }

    fn begin_download(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Value, Option<DownloadDispatch>), OperationFailure> {
        let scope = self.control_transfer_scope(request, context, now)?;
        let begin = Begin::decode(&request.payload)?;
        self.maintain_transfers(now)?;
        let owner = Owner::from(context);
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        if let Some((id, slot)) = self.downloads.slots.iter().find(|(_, slot)| {
            slot.scope == scope && slot.owner == owner && slot.begin.operation == begin.operation
        }) {
            if !slot.begin.matches(&begin) {
                return Err(failure("operationConflict"));
            }
            slot.current(binding, now)?;
            return Ok((slot.descriptor(id)?, None));
        }
        let grant = binding
            .database
            .read(|storage| AttachmentGrant::resolve(storage, &begin.selector, seconds(now)))
            .map_err(|error| match error {
                Error::Invalid => failure("invalidRequest"),
                _ => provider_failure(),
            })?
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        let maximum = begin.requested.min(attachment_limit(begin.rendition));
        let expires = now
            .checked_add_signed(LIFETIME)
            .ok_or_else(provider_failure)?;
        let (id, spool) = self.reserve_transfer(&scope, maximum, SpoolKind::Download)?;
        let grant = Arc::new(grant);
        let (stop, shutdown) = watch::channel(false);
        let (drain, drained) = watch::channel(false);
        let dispatch = DownloadDispatch {
            #[cfg(feature = "service-runtime")]
            header: request.header.clone(),
            id: id.clone(),
            scope: scope.clone(),
            spool: Arc::clone(&spool),
            grant: Arc::clone(&grant),
            selector: begin.selector.clone(),
            rendition: begin.rendition,
            maximum,
            shutdown,
            _drain: drain,
        };
        let slot = Slot {
            scope,
            owner,
            begin,
            expires,
            maximum,
            spool,
            grant,
            stop,
            drained,
            phase: Phase::Fetching,
        };
        let descriptor = slot.descriptor(&id)?;
        self.downloads.slots.insert(id, slot);
        Ok((descriptor, Some(dispatch)))
    }

    pub(super) fn download_status(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        let scope = self.control_transfer_scope(request, context, now)?;
        let id = text(&request.payload, "transferID")?;
        let slot = self.downloads.owned(id, &scope, &Owner::from(context))?;
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        slot.current(binding, now)?;
        slot.descriptor(id)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn withhold_download(
        &mut self,
        job: DownloadDispatch,
    ) -> Result<Vec<u8>, EndpointError> {
        let header = job.header.clone();
        if let Some(slot) = self
            .downloads
            .slots
            .get_mut(&job.id)
            .filter(|slot| slot.scope == job.scope && Arc::ptr_eq(&slot.spool, &job.spool))
        {
            slot.retire();
        }
        drop(job);
        let _ = self.sweep_transfers();
        encode_reply(header, Err(refusal(Failure::Overloaded)))
    }

    pub(super) fn start_cancel_transfer(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        let result = self.cancel_download(&request, context, now);
        match result {
            Ok(Some(drained)) => Ok(RequestStart::CancelTransfer(TransferCancellation {
                header: request.header,
                drained,
            })),
            Ok(None) => encode_reply(request.header, Ok(json!({}))).map(RequestStart::Reply),
            Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
        }
    }

    fn cancel_download(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Option<watch::Receiver<bool>>, OperationFailure> {
        let scope = self.control_transfer_scope(request, context, now)?;
        let id = text(&request.payload, "transferID")?;
        if self
            .downloads
            .slots
            .get(id)
            .is_none_or(|slot| slot.scope != scope)
        {
            return self.uploads.cancel(id, &scope, &Owner::from(context));
        }
        let slot = self.downloads.owned(id, &scope, &Owner::from(context))?;
        slot.retire();
        if Arc::strong_count(&slot.spool) > 1 {
            return Ok(Some(slot.drained.clone()));
        }
        self.downloads.sweep()?;
        Ok(None)
    }

    /// Admit a binary request with the same independent header and body limits
    /// as the embedded endpoint.
    pub fn binary(
        &mut self,
        header: &[u8],
        body: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<BinaryReply, EndpointError> {
        if header.len() > MAXIMUM_BINARY_HEADER_BYTES || body.len() > MAXIMUM_CHUNK_BYTES {
            return Err(EndpointError::FrameTooLarge);
        }
        let request = decode(header)?;
        let (reply, body) = match self.transfer_chunk(&request, body, context, now) {
            Ok((reply, body)) => (Ok(reply), body),
            Err(error) => (Err(error), Vec::new()),
        };
        let header = encode_reply(request.header, reply)?;
        if header.len() > MAXIMUM_BINARY_HEADER_BYTES {
            return Err(EndpointError::FrameTooLarge);
        }
        Ok(BinaryReply { header, body })
    }

    fn transfer_chunk(
        &mut self,
        request: &Request,
        body: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Value, Vec<u8>), OperationFailure> {
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        let chunk = request
            .binary_chunk(body.len())
            .map_err(|error| match error {
                BinaryChunkError::Refused(error) => refusal(error),
                BinaryChunkError::Payload(_) => provider_failure(),
                BinaryChunkError::Bounds(error) => bounds_error(error),
            })?;
        service::check_availability(self.ready, request.deadline.is_some_and(|date| date <= now))
            .map_err(refusal)?;
        let scope = self.transfer_scope(request, context, true)?;
        if chunk.kind == ChunkKind::Write {
            let reply = self.write_upload_chunk(
                chunk.transfer_id,
                chunk.bounds,
                body,
                scope,
                Owner::from(context),
                now,
            )?;
            return Ok((reply, Vec::new()));
        }
        let slot = self
            .downloads
            .owned(chunk.transfer_id, &scope, &Owner::from(context))?;
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        slot.current(binding, now)?;
        read_chunk(chunk.transfer_id, chunk.bounds, &mut slot.phase)
    }

    pub(super) fn control_transfer_scope(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Scope, OperationFailure> {
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        service::check_availability(self.ready, request.deadline.is_some_and(|date| date <= now))
            .map_err(refusal)?;
        self.transfer_scope(request, context, false)
    }

    fn transfer_scope(
        &mut self,
        request: &Request,
        context: Session<'_>,
        binary: bool,
    ) -> Result<Scope, OperationFailure> {
        let id = request
            .header
            .account_id
            .as_deref()
            .ok_or_else(|| refusal(Failure::AccountRequired))?;
        let account = identity(id);
        let records = self
            .registry
            .read(accounts)
            .map_err(|_| provider_failure())?;
        let record = records
            .get(&account)
            .filter(|record| record.visible(context))
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        let generation =
            matching_binding(&mut self.account_databases, &account, record).and_then(|binding| {
                #[cfg(feature = "service-runtime")]
                if matches!(
                    request.operation.as_str(),
                    "beginDownloadTransfer" | "beginUploadTransfer" | "finalizeUploadTransfer"
                ) && binding
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| !runtime.can_dispatch())
                {
                    return None;
                }
                binding.provider
            });
        let access = account_access(request, record, generation.is_some());
        if binary {
            service::admit_binary(access).map_err(refusal)?;
        } else {
            service::route_control(request.operation.as_bytes(), access).map_err(refusal)?;
        }
        if context.session.is_empty() {
            return Err(refusal(Failure::NotAuthorized));
        }
        Ok(Scope {
            account,
            generation: generation.ok_or_else(provider_failure)?,
        })
    }

    pub(super) fn reserve_transfer(
        &mut self,
        scope: &Scope,
        maximum: u64,
        kind: SpoolKind,
    ) -> Result<(String, Arc<Spool>), OperationFailure> {
        let mut account_count = 0;
        let mut account_bytes = 0;
        let mut count = 0;
        let mut total_bytes = 0;
        let downloads = self
            .downloads
            .slots
            .values()
            .map(|slot| (slot.scope.account.as_str(), slot.maximum));
        for (account, bytes) in downloads.chain(self.uploads.reservations()) {
            count += 1;
            total_bytes += bytes;
            if account == scope.account {
                account_count += 1;
                account_bytes += bytes;
            }
        }
        if account_count >= MAXIMUM_ACCOUNT_TRANSFERS
            || count >= MAXIMUM_SERVICE_TRANSFERS
            || maximum > MAXIMUM_ACCOUNT_BYTES - account_bytes
            || maximum > MAXIMUM_SERVICE_BYTES - total_bytes
        {
            return Err(refusal(Failure::Overloaded));
        }
        let directory = self.ownership.as_ref().ok_or_else(provider_failure)?;
        if !self.spools_recovered {
            Spool::reclaim(directory).map_err(|_| provider_failure())?;
            self.spools_recovered = true;
        }
        let id = uuid::Uuid::new_v4().to_string().to_ascii_uppercase();
        let spool =
            Spool::reserve(Arc::clone(directory), &id, kind).map_err(|_| provider_failure())?;
        Ok((id, Arc::new(spool)))
    }

    pub(super) fn sweep_transfers(&mut self) -> Result<(), OperationFailure> {
        let downloads = self.downloads.sweep();
        downloads.and(self.uploads.sweep())
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn finish_account_transfers(
        &mut self,
        account: &str,
    ) -> Result<(), OperationFailure> {
        for slot in self
            .downloads
            .slots
            .values_mut()
            .filter(|slot| slot.scope.account == account)
        {
            slot.retire();
        }
        self.uploads.retire_account(account);
        let _ = self.sweep_transfers();
        let pending = || refusal(Failure::AccountCleanupPending);
        if self
            .downloads
            .slots
            .values()
            .any(|slot| slot.scope.account == account)
            || self
                .uploads
                .reservations()
                .any(|(owner, _)| owner == account)
        {
            return Err(pending());
        }
        if !self.spools_recovered {
            let owner = self.ownership.as_ref().ok_or_else(pending)?;
            Spool::reclaim(owner).map_err(|_| pending())?;
            self.spools_recovered = true;
        }
        Ok(())
    }

    /// The account executor calls this during periodic maintenance. Active
    /// effects retain their reserved space and directory lease until drained.
    pub fn reap_transfers(&mut self, now: DateTime<Utc>) -> Result<(), EndpointError> {
        self.maintain_transfers(now)
            .map_err(|_| EndpointError::Storage)
    }

    pub(super) fn maintain_transfers(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<(), OperationFailure> {
        if self.downloads.slots.is_empty() && self.uploads.is_empty() {
            return Ok(());
        }
        let accounts = self
            .registry
            .read(accounts)
            .map_err(|_| provider_failure())?;
        for slot in self.downloads.slots.values_mut() {
            let active = slot.scope.active(
                self.account_databases.get(&slot.scope.account),
                accounts.get(&slot.scope.account),
            );
            if slot.expires <= now || !active {
                slot.retire();
            } else if matches!(slot.phase, Phase::Fetching) && Arc::strong_count(&slot.spool) == 1 {
                slot.phase = Phase::Failed(failure("transferExpired"));
            }
        }
        self.uploads
            .maintain(now, &self.account_databases, &accounts);
        self.sweep_transfers()
    }

    pub(super) fn allow_download(
        &mut self,
        provider: &ProviderHandle,
        job: &DownloadDispatch,
        now: DateTime<Utc>,
    ) -> bool {
        if provider.ticket != job.scope.generation
            || provider.account != job.scope.account
            || self.provider_binding(provider).is_err()
        {
            return false;
        }
        let Some(slot) = self.downloads.slots.get_mut(&job.id) else {
            return false;
        };
        if !matches!(slot.phase, Phase::Fetching) || !Arc::ptr_eq(&slot.spool, &job.spool) {
            return false;
        }
        let Some(binding) = self.account_databases.get_mut(&job.scope.account) else {
            return false;
        };
        if let Err(error) = slot.current(binding, now) {
            slot.phase = Phase::Failed(error);
            return false;
        }
        true
    }

    pub(super) fn finish_download(
        &mut self,
        provider: &ProviderHandle,
        job: &DownloadDispatch,
        result: Result<CompletedDownload, DownloadError>,
        now: DateTime<Utc>,
    ) {
        if !self.allow_download(provider, job, now) {
            return;
        }
        let slot = self
            .downloads
            .slots
            .get_mut(&job.id)
            .expect("validated download slot");
        slot.phase = match result {
            Ok(completed) => {
                let length = completed.byte_size();
                match (length <= slot.maximum).then(|| job.spool.open(length)) {
                    Some(Ok(file)) => {
                        completed.commit();
                        Phase::Ready { file, length }
                    }
                    _ => Phase::Failed(failure("invalidResponse")),
                }
            }
            Err(error) => Phase::Failed(download_error(error)),
        };
    }
}

fn read_chunk(
    transfer_id: &str,
    bounds: ChunkBounds,
    phase: &mut Phase,
) -> Result<(Value, Vec<u8>), OperationFailure> {
    let Phase::Ready { file, length } = phase else {
        return Err(failure("operationConflict"));
    };
    let span = bounds.read_span(*length).map_err(bounds_error)?;
    let mut bytes = vec![0; span.count];
    file.seek(SeekFrom::Start(bounds.offset()))
        .map_err(|_| failure("invalidResponse"))?;
    file.read_exact(&mut bytes)
        .map_err(|_| failure("invalidResponse"))?;
    Ok((
        json!({
            "transferID": transfer_id, "nextOffset": span.next_offset.to_string(), "isComplete": span.is_complete
        }),
        bytes,
    ))
}

pub(super) fn text<'a>(payload: &'a Value, field: &str) -> Result<&'a str, OperationFailure> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(provider_failure)
}

pub(super) fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}

pub(super) fn bounds_error(error: ChunkError) -> OperationFailure {
    match error {
        ChunkError::InvalidRequest => failure("invalidRequest"),
        ChunkError::FrameTooLarge => failure("frameTooLarge"),
        ChunkError::OperationConflict => failure("operationConflict"),
    }
}

fn download_error(error: DownloadError) -> OperationFailure {
    match error {
        DownloadError::TooLarge => failure("frameTooLarge"),
        DownloadError::Cancelled => failure("transferExpired"),
        DownloadError::Truncated { .. } => failure("invalidResponse"),
        DownloadError::SignInRequired => OperationFailure {
            code: "providerFailure".into(),
            details: Some(json!({"type": "sessionExpired"})),
        },
        DownloadError::Transport => OperationFailure {
            code: "providerFailure".into(),
            details: Some(json!({
                "type": "transport",
                "message": "The download connection was interrupted. Try again."
            })),
        },
        _ => provider_failure(),
    }
}
