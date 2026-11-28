use super::{
    Binding, ControlHost, EndpointError, OperationFailure, ProviderHandle, RequestStart, Session,
    download::{
        LIFETIME, Owner, Scope, bounds_error, failure,
        spool::{Spool, SpoolKind},
        text,
    },
    encode_reply,
    projection::has_conversation,
    provider::{
        LIMITS,
        commands::{
            birth, decode_operation, dispatch_exists, encode_operation, operation, storage_failure,
            store_operation,
        },
        google::attachment::{MAXIMUM_BYTES, ReceivedUpload},
        seconds,
    },
    provider_failure,
    records::{Record, accounts, equivalent, identity},
    refusal,
};
use crate::{
    channel_http::UploadError,
    operation::State,
    service::Failure,
    service_wire::{Header, Operation, Request, encode_deadline, value::signed},
    storage::{Completion, Error, Reservation, Storage},
    transfer::{ChunkBounds, MAXIMUM_CHUNK_BYTES},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    boxed::Box,
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    string::{String, ToString},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    vec,
    vec::Vec,
};
use tokio::sync::watch;

type Outcome = Result<Value, OperationFailure>;

/// A membership lookup precedes staging or quoting an existing reservation.
pub struct UploadAdmission {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    scope: Scope,
    owner: Owner,
    begin: Begin,
    _work: Arc<()>,
}

impl UploadAdmission {
    pub fn account_id(&self) -> &str {
        &self.scope.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.scope.belongs_to(provider)
    }

    pub(in crate::service_wire::host) fn conversation(&self) -> &str {
        &self.begin.conversation
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(refusal(Failure::Overloaded)))
    }
}

/// One provider attempt. The ticket owns the staged file and keeps the
/// service directory leased until its finalization settles.
pub struct UploadDispatch {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    scope: Scope,
    id: String,
    operation: String,
    intent: Vec<u8>,
    pub(super) conversation: String,
    pub(super) metadata: Metadata,
    pub(super) file: Option<File>,
    spool: Arc<Spool>,
    _drain: watch::Sender<bool>,
    pub(super) shutdown: watch::Receiver<bool>,
    pub(super) progress: Arc<AtomicU64>,
    outcome: watch::Sender<Option<Outcome>>,
    _work: Arc<()>,
}

impl UploadDispatch {
    pub fn account_id(&self) -> &str {
        &self.scope.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        self.scope.belongs_to(provider)
    }
}

/// Matching in-flight finalizations share the same provider attempt and each
/// sends its own correlated reply.
pub struct UploadWait {
    header: Header,
    outcome: watch::Receiver<Option<Outcome>>,
}

impl UploadWait {
    pub async fn finish(mut self) -> Result<Vec<u8>, EndpointError> {
        let outcome = self
            .outcome
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|outcome| outcome.clone())
            .ok_or_else(|| failure("operationUnknown"))
            .and_then(|outcome| outcome);
        encode_reply(self.header, outcome)
    }
}

struct Begin {
    operation: String,
    conversation: String,
    metadata: Metadata,
}

#[derive(Clone)]
pub(super) struct Metadata {
    pub(super) name: String,
    pub(super) content_type: String,
    pub(super) bytes: u64,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
}

impl Begin {
    fn decode(payload: &Value) -> Result<Self, OperationFailure> {
        let operation = text(payload, "operationID")?;
        let conversation = text(payload, "conversationID")?;
        let metadata = &payload["metadata"];
        let name = text(metadata, "name")?;
        let content_type = text(metadata, "contentType")?;
        let bytes = signed(&metadata["byteSize"]).map_err(|_| provider_failure())?;
        let dimension = |name: &str| {
            if metadata[name].is_null() {
                return Ok(None);
            }
            let value = signed(&metadata[name]).map_err(|_| provider_failure())?;
            if !(1..=100_000).contains(&value) {
                return Err(failure("invalidRequest"));
            }
            Ok(Some(value as u32))
        };
        let (width, height) = (dimension("width")?, dimension("height")?);
        if !(1..=128).contains(&operation.len())
            || !(1..=1024).contains(&name.len())
            || !(1..=256).contains(&content_type.len())
            || content_type.chars().any(char::is_control)
            || !(0..=MAXIMUM_BYTES as i64).contains(&bytes)
        {
            return Err(failure("invalidRequest"));
        }
        Ok(Self {
            operation: identity(operation),
            conversation: conversation.into(),
            metadata: Metadata {
                name: name.into(),
                content_type: content_type.into(),
                bytes: bytes as u64,
                width,
                height,
            },
        })
    }

    fn matches(&self, other: &Self) -> bool {
        equivalent(&self.conversation, &other.conversation)
            && equivalent(&self.metadata.name, &other.metadata.name)
            && equivalent(&self.metadata.content_type, &other.metadata.content_type)
            && self.metadata.bytes == other.metadata.bytes
            && self.metadata.width == other.metadata.width
            && self.metadata.height == other.metadata.height
    }
}

enum Phase {
    Receiving(File),
    Uploading(Attempt),
    Retired,
}

struct Attempt {
    operation: String,
    intent: Vec<u8>,
    progress: Arc<AtomicU64>,
    outcome: watch::Receiver<Option<Outcome>>,
    stop: watch::Sender<bool>,
}

struct Slot {
    scope: Scope,
    owner: Owner,
    begin: Begin,
    expires: DateTime<Utc>,
    received: u64,
    spool: Arc<Spool>,
    phase: Phase,
    drained: Option<watch::Receiver<bool>>,
}

impl Slot {
    fn descriptor(&self, id: &str) -> Outcome {
        Ok(json!({
            "id": id, "expiresAt": encode_deadline(self.expires).map_err(|_| provider_failure())?,
            "chunkSize": MAXIMUM_CHUNK_BYTES, "byteSize": self.begin.metadata.bytes,
        }))
    }

    fn current(&self, binding: &mut Binding, now: DateTime<Utc>) -> Result<(), OperationFailure> {
        if self.expires <= now || matches!(self.phase, Phase::Retired) {
            return Err(failure("transferExpired"));
        }
        require_conversation(binding, &self.begin.conversation)
    }

    fn retire(&mut self) {
        if let Phase::Uploading(attempt) = &self.phase {
            attempt.stop.send_replace(true);
        }
        self.phase = Phase::Retired;
    }
}

#[derive(Default)]
pub(super) struct Uploads {
    slots: BTreeMap<String, Slot>,
}

impl Uploads {
    pub(super) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub(super) fn reservations(&self) -> impl Iterator<Item = (&str, u64)> {
        self.slots
            .values()
            .map(|slot| (slot.scope.account.as_str(), slot.begin.metadata.bytes))
    }

    pub(super) fn sweep(&mut self) -> Result<(), OperationFailure> {
        let mut failed = false;
        self.slots.retain(|_, slot| {
            if !matches!(slot.phase, Phase::Retired) || Arc::strong_count(&slot.spool) > 1 {
                return true;
            }
            let keep = slot.spool.cleanup().is_err();
            failed |= keep;
            keep
        });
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
        let _ = self.sweep();
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn retire_account(&mut self, account: &str) {
        for slot in self
            .slots
            .values_mut()
            .filter(|slot| slot.scope.account == account)
        {
            slot.retire();
        }
    }

    pub(super) fn retire_all(&mut self) {
        for slot in self.slots.values_mut() {
            slot.retire();
        }
        let _ = self.sweep();
    }

    pub(super) fn maintain(
        &mut self,
        now: DateTime<Utc>,
        bindings: &BTreeMap<String, Binding>,
        accounts: &BTreeMap<String, Record>,
    ) {
        for slot in self.slots.values_mut() {
            let account = &slot.scope.account;
            let active = slot
                .scope
                .active(bindings.get(account), accounts.get(account));
            let abandoned =
                matches!(slot.phase, Phase::Uploading(_)) && Arc::strong_count(&slot.spool) == 1;
            if slot.expires <= now || !active || abandoned {
                slot.retire();
            }
        }
    }

    pub(super) fn cancel(
        &mut self,
        id: &str,
        scope: &Scope,
        owner: &Owner,
    ) -> Result<Option<watch::Receiver<bool>>, OperationFailure> {
        if self.slots.get(id).is_none_or(|slot| &slot.scope != scope) {
            return Ok(None);
        }
        let slot = self.owned(id, scope, owner)?;
        slot.retire();
        if Arc::strong_count(&slot.spool) > 1 {
            return Ok(slot.drained.clone());
        }
        self.sweep()?;
        Ok(None)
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
    pub(super) fn start_upload_request(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        let planned = (|| {
            let scope = self.control_transfer_scope(&request, context, now)?;
            let begin = Begin::decode(&request.payload)?;
            let binding = self
                .account_databases
                .get_mut(&scope.account)
                .ok_or_else(provider_failure)?;
            require_conversation(binding, &begin.conversation)?;
            let work = self.provider_work(&scope.account)?;
            Ok((scope, begin, work))
        })();
        match planned {
            Ok((scope, begin, work)) => Ok(RequestStart::BeginUpload(Box::new(UploadAdmission {
                header: request.header,
                deadline: request.deadline,
                scope,
                owner: Owner::from(context),
                begin,
                _work: work,
            }))),
            Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
        }
    }

    pub(super) fn finish_upload_admission(
        &mut self,
        provider: &ProviderHandle,
        job: UploadAdmission,
        membership: Result<(), OperationFailure>,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let header = job.header.clone();
        let result = (|| {
            membership?;
            verify_deadline(job.deadline, now)?;
            if !job.belongs_to(provider) || self.provider_binding(provider).is_err() {
                return Err(refusal(Failure::NotAuthorized));
            }
            self.maintain_transfers(now)?;
            let binding = self
                .account_databases
                .get_mut(&job.scope.account)
                .ok_or_else(provider_failure)?;
            require_conversation(binding, &job.begin.conversation)?;
            if let Some((id, slot)) = self.uploads.slots.iter().find(|(_, slot)| {
                slot.scope == job.scope
                    && slot.owner == job.owner
                    && slot.begin.operation == job.begin.operation
            }) {
                if !slot.begin.matches(&job.begin) {
                    return Err(failure("operationConflict"));
                }
                slot.current(binding, now)?;
                return slot.descriptor(id);
            }
            let expires = now
                .checked_add_signed(LIFETIME)
                .ok_or_else(provider_failure)?;
            let (id, spool) =
                self.reserve_transfer(&job.scope, job.begin.metadata.bytes, SpoolKind::Upload)?;
            let file = spool.create_staging_file();
            let slot = Slot {
                scope: job.scope,
                owner: job.owner,
                begin: job.begin,
                expires,
                received: 0,
                spool,
                drained: None,
                phase: match file {
                    Ok(file) => Phase::Receiving(file),
                    Err(_) => Phase::Retired,
                },
            };
            let result = if matches!(slot.phase, Phase::Retired) {
                Err(provider_failure())
            } else {
                slot.descriptor(&id)
            };
            self.uploads.slots.insert(id, slot);
            result
        })();
        encode_reply(header, result)
    }

    pub(super) fn upload_status(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Outcome {
        let scope = self.control_transfer_scope(request, context, now)?;
        let id = text(&request.payload, "transferID")?;
        let slot = self.uploads.owned(id, &scope, &Owner::from(context))?;
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        slot.current(binding, now)?;
        let (phase, progress) = match &slot.phase {
            Phase::Uploading(attempt) => ("uploading", attempt.progress.load(Ordering::Relaxed)),
            _ => ("receiving", 0),
        };
        Ok(json!({
            "transfer": slot.descriptor(id)?, "phase": phase, "stagedBytes": slot.received,
            "providerBytesSent": progress,
        }))
    }

    pub(super) fn write_upload_chunk(
        &mut self,
        id: &str,
        bounds: ChunkBounds,
        body: &[u8],
        scope: Scope,
        owner: Owner,
        now: DateTime<Utc>,
    ) -> Outcome {
        let slot = self.uploads.owned(id, &scope, &owner)?;
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        slot.current(binding, now)?;
        let Phase::Receiving(file) = &mut slot.phase else {
            return Err(failure("operationConflict"));
        };
        let span = bounds
            .write_span(slot.received, slot.begin.metadata.bytes)
            .map_err(bounds_error)?;
        if span.identical_retry_required {
            let mut previous = vec![0; span.chunk.count];
            file.seek(SeekFrom::Start(bounds.offset()))
                .and_then(|_| file.read_exact(&mut previous))
                .map_err(|_| provider_failure())?;
            if previous != body {
                return Err(failure("operationConflict"));
            }
        } else {
            let offset = file
                .seek(SeekFrom::End(0))
                .map_err(|_| provider_failure())?;
            if offset != bounds.offset() {
                slot.retire();
                return Err(failure("operationConflict"));
            }
            if file.write_all(body).is_err() {
                slot.retire();
                return Err(provider_failure());
            }
            slot.received = span.chunk.next_offset;
        }
        Ok(
            json!({"transferID": id, "nextOffset": span.chunk.next_offset.to_string(), "isComplete": span.chunk.is_complete}),
        )
    }

    pub(super) fn start_finalize_upload(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        match self.prepare_finalize(&request, context, now) {
            Ok(Some(effect)) => Ok(effect),
            Ok(None) => encode_reply(request.header, Err(failure("operationUnknown")))
                .map(RequestStart::Reply),
            Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
        }
    }

    fn prepare_finalize(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Option<RequestStart>, OperationFailure> {
        let scope = self.control_transfer_scope(request, context, now)?;
        let id = text(&request.payload, "transferID")?;
        let operation = text(&request.payload, "operationID")?;
        if !(1..=128).contains(&operation.len()) {
            return Err(failure("invalidRequest"));
        }
        let records = self.registry.read(accounts).map_err(storage_failure)?;
        let account = records.get(&scope.account).ok_or_else(provider_failure)?;
        let intent = request
            .canonical_intent(account.id.clone())
            .map_err(|_| provider_failure())?;
        let binding = self
            .account_databases
            .get_mut(&scope.account)
            .ok_or_else(provider_failure)?;
        let previous = binding
            .database
            .write(|storage| existing_receipt(storage, operation, &intent, seconds(now)))
            .map_err(storage_failure)?;
        if let Some(prior) = previous.as_ref() {
            if !matches!(
                State::from_wire(prior.state.as_bytes()),
                State::Accepted | State::Dispatching
            ) {
                let reply = encode_reply(request.header.clone(), final_receipt(prior.clone()))
                    .map_err(|_| provider_failure())?;
                return Ok(Some(RequestStart::Reply(reply)));
            }
        }
        let slot = match self.uploads.owned(id, &scope, &Owner::from(context)) {
            Ok(slot) => slot,
            Err(error)
                if previous
                    .as_ref()
                    .is_some_and(|old| old.state == "dispatching")
                    && error.code == "transferExpired" =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        slot.current(binding, now)?;
        if slot.received != slot.begin.metadata.bytes {
            return Err(failure("invalidRequest"));
        }
        if let Phase::Uploading(attempt) = &slot.phase {
            if attempt.operation != operation || attempt.intent != intent {
                return Err(failure("operationConflict"));
            }
            return Ok(Some(RequestStart::WaitUpload(UploadWait {
                header: request.header.clone(),
                outcome: attempt.outcome.clone(),
            })));
        }
        if previous
            .as_ref()
            .is_some_and(|old| old.state == "dispatching")
        {
            return Ok(None);
        }
        let (spool, conversation, metadata) = (
            Arc::clone(&slot.spool),
            slot.begin.conversation.clone(),
            slot.begin.metadata.clone(),
        );
        let file = spool
            .open(metadata.bytes)
            .map_err(|_| failure("operationConflict"))?;
        let work = self.provider_work(&scope.account)?;
        let slot = self
            .uploads
            .slots
            .get_mut(id)
            .ok_or_else(provider_failure)?;
        let progress = Arc::new(AtomicU64::new(0));
        let (outcome, awaiting) = watch::channel(None);
        let (stop, shutdown) = watch::channel(false);
        let (drain, drained) = watch::channel(false);
        slot.drained = Some(drained);
        slot.phase = Phase::Uploading(Attempt {
            operation: operation.into(),
            intent: intent.clone(),
            progress: Arc::clone(&progress),
            outcome: awaiting,
            stop,
        });
        Ok(Some(RequestStart::FinalizeUpload(Box::new(
            UploadDispatch {
                header: request.header.clone(),
                deadline: request.deadline,
                scope,
                id: id.into(),
                operation: operation.into(),
                intent,
                conversation,
                metadata,
                file: Some(file),
                spool,
                shutdown,
                progress,
                outcome,
                _work: work,
                _drain: drain,
            },
        ))))
    }

    pub(super) fn mark_upload_dispatch(
        &mut self,
        provider: &ProviderHandle,
        job: &UploadDispatch,
        now: DateTime<Utc>,
    ) -> Result<(), OperationFailure> {
        self.check_upload_job(provider, job, now)?;
        let (_, binding) = self
            .provider_binding(provider)
            .map_err(|_| refusal(Failure::NotAuthorized))?;
        binding
            .database
            .write(|storage| {
                let prior = reserve(storage, &job.operation, &job.intent, seconds(now))?;
                if prior.is_some_and(|prior| prior.state != "accepted") {
                    return Ok(false);
                }
                let pending = operation(&job.operation, "dispatching", None, None);
                Ok(store_operation(storage, &pending)? == Completion::Stored)
            })
            .map_err(storage_failure)?
            .then_some(())
            .ok_or_else(|| failure("operationUnknown"))
    }

    pub(super) fn check_upload_job(
        &mut self,
        provider: &ProviderHandle,
        job: &UploadDispatch,
        now: DateTime<Utc>,
    ) -> Result<(), OperationFailure> {
        verify_deadline(job.deadline, now)?;
        self.current_upload_job(provider, job, now)
    }

    fn current_upload_job(
        &mut self,
        provider: &ProviderHandle,
        job: &UploadDispatch,
        now: DateTime<Utc>,
    ) -> Result<(), OperationFailure> {
        if !job.belongs_to(provider) || self.provider_binding(provider).is_err() {
            return Err(refusal(Failure::NotAuthorized));
        }
        let slot = self
            .uploads
            .slots
            .get(&job.id)
            .filter(|slot| Arc::ptr_eq(&slot.spool, &job.spool))
            .ok_or_else(|| failure("transferExpired"))?;
        let Phase::Uploading(attempt) = &slot.phase else {
            return Err(failure("transferExpired"));
        };
        if attempt.operation != job.operation || attempt.intent != job.intent {
            return Err(failure("operationConflict"));
        }
        let binding = self
            .account_databases
            .get_mut(&job.scope.account)
            .ok_or_else(provider_failure)?;
        slot.current(binding, now)
    }

    pub(super) fn finish_upload(
        &mut self,
        provider: &ProviderHandle,
        job: UploadDispatch,
        result: Result<ReceivedUpload, OperationFailure>,
        stage: UploadStage,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, EndpointError> {
        let outcome = if stage != UploadStage::Unreserved {
            self.record_upload(provider, &job, result, stage, now)
        } else {
            match result {
                Err(error) => Err(error),
                Ok(_) => Err(failure("operationUnknown")),
            }
        };
        self.release_upload(job, outcome)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn withhold_upload(
        &mut self,
        job: UploadDispatch,
    ) -> Result<Vec<u8>, EndpointError> {
        self.release_upload(job, Err(refusal(Failure::Overloaded)))
    }

    fn release_upload(
        &mut self,
        mut job: UploadDispatch,
        outcome: Outcome,
    ) -> Result<Vec<u8>, EndpointError> {
        let header = job.header.clone();
        if let Some(slot) = self.uploads.slots.get_mut(&job.id) {
            if Arc::ptr_eq(&slot.spool, &job.spool) {
                slot.retire();
            }
        }
        // Acknowledgement always follows the database transaction. The
        // cancellation waiter only wakes after the spool writer is released.
        job.file.take();
        let notifier = job.outcome.clone();
        drop(job);
        let _ = self.sweep_transfers();
        notifier.send_replace(Some(outcome.clone()));
        encode_reply(header, outcome)
    }

    fn record_upload(
        &mut self,
        provider: &ProviderHandle,
        job: &UploadDispatch,
        result: Result<ReceivedUpload, OperationFailure>,
        stage: UploadStage,
        now: DateTime<Utc>,
    ) -> Outcome {
        let visible = self.current_upload_job(provider, job, now).is_ok();
        let (account, binding) = self
            .provider_binding(provider)
            .map_err(|_| failure("operationUnknown"))?;
        binding
            .database
            .write(|storage| {
                if !dispatch_exists(storage, &job.operation)? {
                    return Err(Error::Unknown);
                }
                match result {
                    Ok(attachment)
                        if visible
                            && attachment.matches_member(&account.self_id)
                            && has_conversation(storage, &job.conversation)? =>
                    {
                        let record = operation(
                            &job.operation,
                            "succeeded",
                            Some(attachment.value.clone()),
                            None,
                        );
                        if store_operation(storage, &record)? == Completion::Stored {
                            attachment.remember(storage, &job.conversation, seconds(now))?;
                            return Ok(Ok(attachment.value));
                        }
                    }
                    Err(error) if visible && stage == UploadStage::Reserved => {
                        let record = operation(&job.operation, "failed", None, Some(error.clone()));
                        if store_operation(storage, &record)? == Completion::Stored {
                            return Ok(Err(error));
                        }
                    }
                    _ => {
                        let record = operation(&job.operation, "unknown", None, None);
                        store_operation(storage, &record)?;
                    }
                }
                Ok(Err(failure("operationUnknown")))
            })
            .map_err(|_| failure("operationUnknown"))?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadStage {
    Unreserved,
    Reserved,
    Submitted,
}

fn require_conversation(binding: &mut Binding, id: &str) -> Result<(), OperationFailure> {
    if binding
        .database
        .read(|storage| has_conversation(storage, id))
        .map_err(storage_failure)?
    {
        Ok(())
    } else {
        Err(refusal(Failure::NotAuthorized))
    }
}

fn verify_deadline(
    deadline: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), OperationFailure> {
    if deadline.is_some_and(|deadline| deadline <= now) {
        Err(refusal(Failure::DeadlineExceeded))
    } else {
        Ok(())
    }
}

fn reserve(
    storage: &mut Storage<'_>,
    id: &str,
    intent: &[u8],
    now: f64,
) -> Result<Option<Operation>, Error> {
    let accepted = encode_operation(&operation(id, "accepted", None, None))?;
    let mut prior = None;
    storage.reserve(
        Reservation {
            id: id.as_bytes(),
            intent,
            accepted: &accepted,
            birth: birth(id),
        },
        LIMITS,
        || now,
        |bytes| {
            prior = Some(decode_operation(bytes)?);
            Ok(())
        },
    )?;
    Ok(prior)
}

fn existing_receipt(
    storage: &mut Storage<'_>,
    id: &str,
    intent: &[u8],
    now: f64,
) -> Result<Option<Operation>, Error> {
    let mut existing = false;
    storage.operation(id.as_bytes(), |_| {
        existing = true;
        Ok(())
    })?;
    if existing {
        reserve(storage, id, intent, now)
    } else {
        Ok(None)
    }
}

fn final_receipt(receipt: Operation) -> Outcome {
    match State::from_wire(receipt.state.as_bytes()) {
        State::Succeeded => receipt.result.ok_or_else(|| failure("invalidResponse")),
        State::Failed => Err(receipt
            .failure
            .unwrap_or_else(|| failure("internalFailure"))),
        _ => Err(failure("operationUnknown")),
    }
}

pub(super) fn attachment_failure(error: super::GoogleAttachmentError) -> OperationFailure {
    use super::GoogleAttachmentError as E;
    match error {
        E::InvalidUpload => failure("invalidRequest"),
        E::NotAuthorized => refusal(Failure::NotAuthorized),
        E::Upload(UploadError::Cancelled) => failure("transferExpired"),
        E::Storage(error) => storage_failure(error),
        _ => provider_failure(),
    }
}
