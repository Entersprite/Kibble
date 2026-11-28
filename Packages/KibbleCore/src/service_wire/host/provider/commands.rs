#[cfg(feature = "service-runtime")]
use super::{
    google::{
        blocked::BlockedRequest,
        directory_query::DirectoryRequest,
        drafts::{DraftRequest, SendDraft},
        history::HistoryRequest,
        label_requests::MessageLabelRequest,
        management::{ManagementRequest, mutation::ConversationWrite},
        people::PeopleRequest,
        roster::RosterRequest,
        scheduled::ScheduledRequest,
        search::SearchRequest,
        stars::StarPageRequest,
        thread_follow::ThreadFollowRequest,
    },
    query::QueryWait,
};
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) mod scoped;
use super::{
    LIMITS, ProviderHandle, fields::Fields, forward::ForwardAddress, message::values_match, seconds,
};
use crate::{
    operation::State,
    service::{AccountAccess, Failure},
    service_wire::{
        Header, Operation, OperationFailure, Request, Version,
        host::{
            ControlHost, EndpointError, Session, account_access, decode, encode_reply,
            matching_binding,
            projection::has_conversation,
            provider_failure,
            records::{accounts, identity},
            refusal,
        },
        value,
    },
    storage::{Completion, Error, OperationBirth, Reservation, Storage},
    work::{Limits as WorkLimits, Usage},
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
#[cfg(feature = "provider-http")]
use std::boxed::Box;
use std::{
    borrow::ToOwned,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

pub enum RequestStart {
    Reply(Vec<u8>),
    Dispatch(CommandDispatch),
    #[cfg(feature = "service-runtime")]
    SetAccountEnabled(Request),
    #[cfg(feature = "service-runtime")]
    RunAccountLink(Request),
    #[cfg(feature = "service-runtime")]
    RunAccountCleanup(Request),
    #[cfg(feature = "service-runtime")]
    LoadMembers(RosterRequest),
    #[cfg(feature = "service-runtime")]
    LoadHistory(HistoryRequest),
    #[cfg(feature = "service-runtime")]
    LoadDirectory(DirectoryRequest),
    #[cfg(feature = "service-runtime")]
    WaitQuery(QueryWait),
    #[cfg(feature = "service-runtime")]
    SetThreadFollowed(ThreadFollowRequest),
    #[cfg(feature = "service-runtime")]
    MessageLabels(Box<MessageLabelRequest>),
    #[cfg(feature = "service-runtime")]
    LoadStars(StarPageRequest),
    #[cfg(feature = "service-runtime")]
    SearchMessages(Box<SearchRequest>),
    #[cfg(feature = "service-runtime")]
    ReadPeople(Box<PeopleRequest>),
    #[cfg(feature = "service-runtime")]
    Management(Box<ManagementRequest>),
    #[cfg(feature = "service-runtime")]
    WriteConversation(Box<ConversationWrite>),
    #[cfg(feature = "service-runtime")]
    SyncedDrafts(Box<DraftRequest>),
    #[cfg(feature = "service-runtime")]
    Scheduled(Box<ScheduledRequest>),
    #[cfg(feature = "service-runtime")]
    Blocked(Box<BlockedRequest>),
    #[cfg(feature = "service-runtime")]
    WaitTypingPolicy(super::super::PolicyTypingWait),
    #[cfg(feature = "service-runtime")]
    WaitCallState(Box<super::super::call_sources::StateWait>),
    #[cfg(feature = "service-runtime")]
    WaitCallCommand(Box<super::super::call_driver::CommandWait>),
    #[cfg(feature = "service-runtime")]
    MeetingLink(Box<super::super::call_sources::LinkRequest>),
    #[cfg(feature = "service-runtime")]
    MeetingJoin(Box<super::super::call_driver::JoinRequest>),
    #[cfg(feature = "provider-http")]
    Download {
        reply: Vec<u8>,
        dispatch: super::super::DownloadDispatch,
    },
    #[cfg(feature = "provider-http")]
    CancelTransfer(super::super::TransferCancellation),
    #[cfg(feature = "provider-http")]
    BeginUpload(Box<super::super::UploadAdmission>),
    #[cfg(feature = "provider-http")]
    FinalizeUpload(Box<super::super::UploadDispatch>),
    #[cfg(feature = "provider-http")]
    WaitUpload(super::super::UploadWait),
}

/// A single reserved provider attempt. Deferred mutations commit the dispatch
/// marker after their final checks. Keep the token until completion.
pub struct CommandDispatch {
    header: Header,
    operation_id: String,
    account_id: String,
    deadline: Option<DateTime<Utc>>,
    provider: ProviderHandle,
    command: Option<MessageCommand>,
    #[cfg(feature = "service-runtime")]
    pub(super) saved_draft: Option<Box<SendDraft>>,
    #[cfg(feature = "service-runtime")]
    pub(super) pending_mutation: Option<scoped::PendingMutation>,
    _permit: Arc<()>,
}

impl CommandDispatch {
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, owner: &ProviderHandle) -> bool {
        owner.account == self.provider.account && owner.ticket == self.provider.ticket
    }

    fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.deadline.is_some_and(|deadline| deadline <= now)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn deadline(&self) -> Option<DateTime<Utc>> {
        self.deadline
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn refuse(self, error: OperationFailure) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(error))
    }
}

#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) async fn until_deadline(
    deadline: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    match deadline {
        Some(deadline) => tokio::time::sleep((deadline - now).to_std().unwrap_or_default()).await,
        None => core::future::pending().await,
    }
}

/// A decoded ChatCommand object for a provider's existing domain adapter.
pub struct MessageCommand(Value);

impl MessageCommand {
    pub fn into_value(self) -> Value {
        self.0
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn value(&self) -> &Value {
        &self.0
    }
}

/// Only positive evidence that nothing was transmitted permits NotSubmitted.
#[derive(Clone, Copy)]
pub enum CommandOutcome {
    Submitted,
    #[cfg(feature = "service-runtime")]
    SubmittedDraft(bool),
    NotSubmitted,
    #[cfg(feature = "service-runtime")]
    StatusRejected,
    Indeterminate,
    AuthenticationLost,
}

impl ControlHost {
    /// Begins a request on a transport with a provider driver. Local queries
    /// return their replies immediately. Message commands may need one effect.
    pub fn start_request(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        let request = decode(bytes)?;
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "readCallState"
                | "createMeetingLink"
                | "previewMeetingLink"
                | "joinMeetingCall"
                | "controlConversationCall"
                | "controlCall"
                | "controlCallInteraction"
                | "performCallActivity"
                | "inviteCallParticipant"
        ) {
            return match super::super::call_sources::start(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "setAccountEnabled" {
            return Ok(RequestStart::SetAccountEnabled(request));
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "completeAccountLink" | "cancelAccountLink"
        ) {
            return Ok(RequestStart::RunAccountLink(request));
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "signOutAccount" | "removeAccount" | "retryAccountRecovery"
        ) {
            return Ok(RequestStart::RunAccountCleanup(request));
        }
        #[cfg(feature = "service-runtime")]
        if super::super::typing::is_policy_write(&request) {
            return self.start_policy_update(request, context, now);
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "loadThread" | "loadMessages" | "loadFollowedThreads"
        ) {
            return match HistoryRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "setThreadFollowed" {
            return match ThreadFollowRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(RequestStart::SetThreadFollowed(job)),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "getMessagePins" | "setMessagePinned" | "setMessageStarred"
        ) {
            return match MessageLabelRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "getStarredMessages" {
            return match StarPageRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(RequestStart::LoadStars(job)),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "searchMessages" {
            return match SearchRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(RequestStart::SearchMessages(Box::new(job))),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "getConversationDetails"
                | "getCallAvailability"
                | "getConversionConsequences"
                | "getConversationEmail"
                | "getConversationIntegrations"
                | "searchConversationApps"
                | "getWebhookDeliveryURL"
                | "getParticipants"
                | "getConversationPreview"
                | "browseSpaces"
                | "setNotificationSetting"
                | "setConversationMute"
        ) {
            return match ManagementRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(RequestStart::Management(Box::new(job))),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "createConversation"
                | "openDirectConversation"
                | "openConversationApp"
                | "invokeCardAction"
                | "mutateConversation"
        ) {
            return match ConversationWrite::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(request.operation.as_str(), "searchPeople" | "getMembership") {
            return match PeopleRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(RequestStart::ReadPeople(Box::new(job))),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "getSyncedDrafts" | "writeSyncedDraft"
        ) {
            return match DraftRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "getScheduledMessages"
                | "scheduleMessage"
                | "editScheduledMessage"
                | "rescheduleMessage"
                | "cancelScheduledMessage"
                | "sendScheduledMessageNow"
        ) {
            return match ScheduledRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if matches!(
            request.operation.as_str(),
            "getBlockedPeople"
                | "unblockPerson"
                | "getBlockedConversations"
                | "unblockConversation"
        ) {
            return match BlockedRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "loadConversations" {
            return match DirectoryRequest::admit(self, &request, context, now) {
                Ok(job) => Ok(job),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "getCapabilities" {
            let result = self
                .provider_target(&request, context, now)
                .and_then(|(_, provider)| {
                    if !request.payload.is_object() {
                        return Err(failure("invalidRequest"));
                    }
                    let (_, binding) = self
                        .provider_binding(&provider)
                        .map_err(|_| provider_failure())?;
                    binding
                        .runtime
                        .as_ref()
                        .map(|status| status.capabilities())
                        .ok_or_else(|| refusal(Failure::Overloaded))
                });
            return encode_reply(request.header, result).map(RequestStart::Reply);
        }
        #[cfg(feature = "service-runtime")]
        if request.operation == "sendHint" && request.payload["command"]["type"] == "loadMembers" {
            let result = RosterRequest::admit(self, &request, context, now);
            return match result {
                Ok(Some(job)) => Ok(RequestStart::LoadMembers(job)),
                Ok(None) => encode_reply(request.header, Ok(json!({}))).map(RequestStart::Reply),
                Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
            };
        }
        #[cfg(feature = "provider-http")]
        match request.operation.as_str() {
            "beginDownloadTransfer" => return self.start_download_request(request, context, now),
            "beginUploadTransfer" => return self.start_upload_request(request, context, now),
            "finalizeUploadTransfer" => return self.start_finalize_upload(request, context, now),
            "cancelTransfer" => return self.start_cancel_transfer(request, context, now),
            _ => {}
        }
        self.start_control(request, context, now)
    }

    fn start_control(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        if request.operation != "sendCommand" {
            let result = self.execute(&request, context, now);
            return encode_reply(request.header, result).map(RequestStart::Reply);
        }
        match self.begin_command(&request, context, now) {
            Ok(Begin::Dispatch(dispatch)) => Ok(RequestStart::Dispatch(dispatch)),
            Ok(Begin::Existing(receipt)) => {
                encode_reply(request.header, Ok(receipt)).map(RequestStart::Reply)
            }
            Err(error) => encode_reply(request.header, Err(error)).map(RequestStart::Reply),
        }
    }

    /// Claims the command once, for the provider generation that earned it.
    /// The driver runs its effect after this returns, outside the SQLite transaction.
    pub fn take_command(
        &mut self,
        dispatch: &mut CommandDispatch,
        owner: &ProviderHandle,
        now: DateTime<Utc>,
    ) -> Option<MessageCommand> {
        let command = dispatch.command.as_ref()?;
        if !self.command_can_submit(dispatch, owner, &command.0, now) {
            return None;
        }
        dispatch.command.take()
    }

    pub(super) fn command_can_submit(
        &mut self,
        dispatch: &CommandDispatch,
        owner: &ProviderHandle,
        command: &Value,
        now: DateTime<Utc>,
    ) -> bool {
        if !dispatch.belongs_to(owner) || dispatch.is_expired(now) {
            return false;
        }
        let Ok((_, binding)) = self.provider_binding(owner) else {
            return false;
        };
        #[cfg(feature = "service-runtime")]
        if binding
            .runtime
            .as_ref()
            .is_some_and(|status| !status.can_dispatch())
        {
            return false;
        }
        binding
            .database
            .read(|storage| {
                if !dispatch_exists(storage, &dispatch.operation_id)? {
                    return Ok(false);
                }
                authorize(storage, command, seconds(now)).map(|result| result.is_ok())
            })
            .unwrap_or(false)
    }

    /// Completes the reserved request using the outcome of the original effect.
    /// A detached generation cannot modify the replacement account cache.
    pub fn complete_command(
        &mut self,
        dispatch: CommandDispatch,
        outcome: CommandOutcome,
    ) -> Result<Vec<u8>, EndpointError> {
        #[cfg(feature = "service-runtime")]
        if dispatch.pending_mutation.is_some() {
            return dispatch.refuse(refusal(Failure::Overloaded));
        }
        let CommandDispatch {
            header,
            operation_id,
            provider,
            command,
            _permit,
            ..
        } = dispatch;
        let outcome = match command {
            #[cfg(feature = "service-runtime")]
            Some(command)
                if matches!(
                    command.0["type"].as_str(),
                    Some("setStatus" | "setAvailability")
                ) =>
            {
                CommandOutcome::StatusRejected
            }
            Some(_) => CommandOutcome::NotSubmitted,
            None => outcome,
        };
        let result = self.record_command(&provider, &operation_id, outcome);
        encode_reply(header, result)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn complete_command_event(
        &mut self,
        dispatch: CommandDispatch,
        outcome: CommandOutcome,
        event: &Value,
        now: DateTime<Utc>,
    ) -> Result<(Vec<u8>, bool), EndpointError> {
        self.complete_command_events(dispatch, outcome, core::slice::from_ref(event), now, |_| {
            Ok(())
        })
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn complete_command_events(
        &mut self,
        dispatch: CommandDispatch,
        outcome: CommandOutcome,
        events: &[Value],
        now: DateTime<Utc>,
        finish: impl FnOnce(&mut Storage<'_>) -> Result<(), Error>,
    ) -> Result<(Vec<u8>, bool), EndpointError> {
        let operation = command_operation(&dispatch.operation_id, outcome);
        let settled = (|| {
            if dispatch.command.is_some() {
                return Err(Error::Conflict);
            }
            let frames = events
                .iter()
                .map(serde_json::to_vec)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| Error::Codec)?;
            let frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
            let checkpoint = self
                .provider_checkpoint(&dispatch.provider)
                .map_err(|_| Error::Conflict)?;
            let id = std::format!("google-command:{}", uuid::Uuid::new_v4());
            self.commit_provider_with(
                &dispatch.provider,
                &super::ProviderDelivery {
                    id: &id,
                    events: &frames,
                    previous_checkpoint: checkpoint.as_deref(),
                    checkpoint: checkpoint.as_deref(),
                    is_live: false,
                },
                now,
                |storage| {
                    if !dispatch_exists(storage, &dispatch.operation_id)?
                        || store_operation(storage, &operation)? != Completion::Stored
                    {
                        return Err(Error::Conflict);
                    }
                    finish(storage)
                },
            )
            .map_err(|_| Error::Conflict)?;
            Ok(())
        })()
        .is_ok();
        let result = if settled {
            receipt(operation)
        } else {
            Err(failure("operationUnknown"))
        };
        encode_reply(dispatch.header, result).map(|reply| (reply, settled))
    }

    fn begin_command(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Begin, OperationFailure> {
        let (record, provider) = self.provider_target(request, context, now)?;
        let permit = self.provider_work(&provider.account)?;
        let binding = self
            .account_databases
            .get_mut(&provider.account)
            .ok_or_else(provider_failure)?;
        let (id, command) = decode_command(&request.payload)?;
        let draft = request
            .payload
            .get("draft")
            .filter(|value| !value.is_null());
        #[cfg(not(feature = "service-runtime"))]
        if draft.is_some() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        #[cfg(feature = "service-runtime")]
        let saved_draft = draft
            .map(|draft| SendDraft::admit(draft, &command.0, binding))
            .transpose()?
            .map(Box::new);
        #[cfg(feature = "service-runtime")]
        let mutation = scoped::ScopedMutation::decode(&command.0)?;
        #[cfg(feature = "service-runtime")]
        let deferred = mutation.is_some();
        #[cfg(not(feature = "service-runtime"))]
        let deferred = false;
        #[cfg(feature = "service-runtime")]
        if deferred && binding.runtime.is_none() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let intent = request
            .canonical_intent(record.id.clone())
            .map_err(|_| provider_failure())?;
        let now = seconds(now);
        let preparation = binding
            .database
            .write(|storage| prepare(storage, id, &intent, &command.0, now, deferred))
            .map_err(storage_failure)??;
        match preparation {
            Preparation::Existing(receipt) => Ok(Begin::Existing(receipt)),
            Preparation::Dispatch => {
                #[cfg(feature = "service-runtime")]
                let pending_mutation = mutation
                    .map(|mutation| {
                        binding
                            .runtime
                            .as_mut()
                            .ok_or_else(provider_failure)?
                            .mutation_lanes
                            .admit(id, mutation, &permit)
                    })
                    .transpose()?;
                Ok(Begin::Dispatch(CommandDispatch {
                    header: request.header.clone(),
                    account_id: record.id,
                    deadline: request.deadline,
                    operation_id: id.to_owned(),
                    provider,
                    command: Some(command),
                    #[cfg(feature = "service-runtime")]
                    saved_draft,
                    #[cfg(feature = "service-runtime")]
                    pending_mutation,
                    _permit: permit,
                }))
            }
        }
    }

    pub(in crate::service_wire::host) fn provider_target(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<(crate::service_wire::host::Record, ProviderHandle), OperationFailure> {
        self.provider_target_with_readiness(request, context, now, true)
    }

    pub(in crate::service_wire::host) fn provider_target_with_readiness(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
        _requires_ready_channel: bool,
    ) -> Result<(crate::service_wire::host::Record, ProviderHandle), OperationFailure> {
        // Version and availability precede scoped admission even if the
        // account has disappeared or its database cannot be read.
        Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        crate::service::check_availability(
            self.ready,
            request.deadline.is_some_and(|date| date <= now),
        )
        .map_err(refusal)?;
        let account = request
            .header
            .account_id
            .as_deref()
            .ok_or_else(|| refusal(Failure::AccountRequired))?;
        let key = identity(account);
        let mut records = self.registry.read(accounts).map_err(storage_failure)?;
        let record = records
            .remove(&key)
            .filter(|record| record.visible(context))
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        #[cfg(feature = "service-runtime")]
        if self.transition_active(&key) {
            return Err(refusal(Failure::Overloaded));
        }
        let provider =
            matching_binding(&mut self.account_databases, &key, &record).and_then(|binding| {
                #[cfg(feature = "service-runtime")]
                if _requires_ready_channel
                    && binding
                        .runtime
                        .as_ref()
                        .is_some_and(|status| !status.can_dispatch())
                {
                    return None;
                }
                binding.provider
            });
        let access: AccountAccess = account_access(request, &record, provider.is_some());
        crate::service::route_control(request.operation.as_bytes(), access).map_err(refusal)?;
        let ticket = provider.ok_or_else(|| refusal(Failure::Overloaded))?;
        Ok((record, ProviderHandle::new(key, ticket)))
    }

    pub(in crate::service_wire::host) fn provider_work(
        &mut self,
        account: &str,
    ) -> Result<Arc<()>, OperationFailure> {
        let overall = self
            .account_databases
            .values()
            .flat_map(|binding| &binding.commands)
            .filter(|permit| permit.strong_count() != 0)
            .count();
        let binding = self
            .account_databases
            .get_mut(account)
            .ok_or_else(provider_failure)?;
        binding.commands.retain(|permit| permit.strong_count() != 0);
        if !WorkLimits::new(16, 4, 1, 4).admits(
            Usage {
                active: overall,
                background: 0,
            },
            Usage {
                active: binding.commands.len(),
                background: 0,
            },
            true,
        ) {
            return Err(refusal(Failure::Overloaded));
        }
        let work = Arc::new(());
        binding.commands.push(Arc::downgrade(&work));
        Ok(work)
    }

    fn record_command(
        &mut self,
        owner: &ProviderHandle,
        id: &str,
        outcome: CommandOutcome,
    ) -> Result<Value, OperationFailure> {
        let (_, binding) = self
            .provider_binding(owner)
            .map_err(|_| failure("operationUnknown"))?;
        let operation = command_operation(id, outcome);
        let completion = binding.database.write(|storage| {
            if !dispatch_exists(storage, id)? {
                return Err(Error::Unknown);
            }
            store_operation(storage, &operation)
        });
        if matches!(outcome, CommandOutcome::AuthenticationLost) {
            self.lose_provider_authentication(owner);
        }
        match completion {
            Ok(Completion::Stored) => receipt(operation),
            _ => Err(failure("operationUnknown")),
        }
    }
}

fn command_operation(id: &str, outcome: CommandOutcome) -> Operation {
    match outcome {
        CommandOutcome::Submitted => operation(id, "succeeded", Some(json!({})), None),
        #[cfg(feature = "service-runtime")]
        CommandOutcome::SubmittedDraft(consumed) => operation(
            id,
            "succeeded",
            Some(json!({"draftConsumed":consumed})),
            None,
        ),
        CommandOutcome::NotSubmitted => {
            operation(id, "failed", None, Some(failure("messageNotSent")))
        }
        #[cfg(feature = "service-runtime")]
        CommandOutcome::StatusRejected => operation(
            id,
            "failed",
            None,
            Some(OperationFailure {
                code: "providerFailure".into(),
                details: Some(json!({"type":"unknown","message":"Could not change your status."})),
            }),
        ),
        CommandOutcome::Indeterminate => operation(id, "unknown", None, Some(provider_failure())),
        CommandOutcome::AuthenticationLost => operation(
            id,
            "unknown",
            None,
            Some(OperationFailure {
                code: "providerFailure".into(),
                details: Some(json!({"type":"sessionExpired"})),
            }),
        ),
    }
}

pub(in crate::service_wire::host) fn dispatch_exists(
    storage: &Storage<'_>,
    id: &str,
) -> Result<bool, Error> {
    let mut dispatching = false;
    storage.operation(id.as_bytes(), |bytes| {
        dispatching =
            State::from_wire(decode_operation(bytes)?.state.as_bytes()) == State::Dispatching;
        Ok(())
    })?;
    Ok(dispatching)
}

enum Begin {
    Existing(Value),
    Dispatch(CommandDispatch),
}

enum Preparation {
    Existing(Value),
    Dispatch,
}

fn prepare(
    storage: &mut Storage<'_>,
    id: &str,
    intent: &[u8],
    command: &Value,
    now: f64,
    deferred: bool,
) -> Result<Result<Preparation, OperationFailure>, Error> {
    let accepted = operation(id, "accepted", None, None);
    let mut existing = None;
    storage.reserve(
        Reservation {
            id: id.as_bytes(),
            intent,
            accepted: &encode_operation(&accepted)?,
            birth: birth(id),
        },
        LIMITS,
        || now,
        |bytes| {
            existing = Some(decode_operation(bytes)?);
            Ok(())
        },
    )?;
    if let Some(existing) = existing {
        if State::from_wire(existing.state.as_bytes()) != State::Accepted {
            return Ok(receipt(existing).map(Preparation::Existing));
        }
    }
    if deferred {
        return Ok(Ok(Preparation::Dispatch));
    }
    match authorize(storage, command, now) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Ok(Err(error)),
        Err(error) => return Err(error),
    }
    let dispatching = operation(id, "dispatching", None, None);
    Ok(match store_operation(storage, &dispatching)? {
        Completion::Stored => Ok(Preparation::Dispatch),
        Completion::Uncertain => Err(failure("operationUnknown")),
    })
}

fn decode_command(payload: &Value) -> Result<(&str, MessageCommand), OperationFailure> {
    let fields = Fields::new(payload).map_err(storage_failure)?;
    let id = fields.text("operationID").map_err(storage_failure)?;
    let command = fields.value("command").ok_or_else(provider_failure)?;
    let decoded = Fields::new(command).map_err(storage_failure)?;
    let keys: &[&str] = match decoded.text("type").map_err(storage_failure)? {
        "setTyping"
        | "watchPresence"
        | "watchConversationActivity"
        | "loadMembers"
        | "reportActivity" => {
            return Err(failure("invalidRequest"));
        }
        "sendMessage" => {
            decoded.text("conversationID").map_err(storage_failure)?;
            decoded.text("text").map_err(storage_failure)?;
            decoded.optional_text("localID").map_err(storage_failure)?;
            &[
                "type",
                "conversationID",
                "threadID",
                "text",
                "localID",
                "attachments",
                "mentions",
                "content",
            ]
        }
        "editMessage" => {
            decoded.text("id").map_err(storage_failure)?;
            decoded.text("text").map_err(storage_failure)?;
            &[
                "type",
                "id",
                "conversationID",
                "threadID",
                "text",
                "mentions",
                "content",
            ]
        }
        "deleteMessage" => {
            decoded.text("id").map_err(storage_failure)?;
            &["type", "id", "conversationID", "threadID"]
        }
        "setReaction" => {
            decoded.text("messageID").map_err(storage_failure)?;
            decoded.text("emoji").map_err(storage_failure)?;
            decoded
                .boolean("add")
                .map_err(storage_failure)?
                .ok_or_else(provider_failure)?;
            &[
                "type",
                "messageID",
                "emoji",
                "add",
                "conversationID",
                "threadID",
                "customEmoji",
            ]
        }
        #[cfg(feature = "service-runtime")]
        "setStatus" | "setAvailability" => {
            super::google::own_status::OwnMutation::decode(command)?;
            &["type", "status", "availability"]
        }
        #[cfg(feature = "service-runtime")]
        "markRead" | "markThreadRead" | "setThreadUnreadMark" => {
            &["type", "conversationID", "threadID", "upTo", "at"]
        }
        #[cfg(feature = "service-runtime")]
        "conversationAction" => &["type", "conversationID", "action"],
        _ => return Err(refusal(Failure::UnsupportedOperation)),
    };
    decoded
        .optional_text("conversationID")
        .map_err(storage_failure)?;
    decoded.optional_text("threadID").map_err(storage_failure)?;
    let mut typed = Map::new();
    for &key in keys {
        let Some(value) = decoded.value(key) else {
            continue;
        };
        let value = match key {
            "attachments" => Value::Array(
                decoded
                    .array(key)
                    .map_err(storage_failure)?
                    .iter()
                    .map(typed_attachment)
                    .collect::<Result<_, _>>()
                    .map_err(storage_failure)?,
            ),
            "mentions" => Value::Array(decoded.array(key).map_err(storage_failure)?.to_vec()),
            "content" | "customEmoji" => {
                decoded.object(key).map_err(storage_failure)?;
                value.clone()
            }
            _ => value.clone(),
        };
        typed.insert(key.into(), value);
    }
    Ok((id, MessageCommand(Value::Object(typed))))
}

pub(in crate::service_wire::host) fn authorize(
    storage: &Storage<'_>,
    command: &Value,
    now: f64,
) -> Result<Result<(), OperationFailure>, Error> {
    let command = Fields::new(command)?;
    if command.text("type")? != "sendMessage" {
        return Ok(Ok(()));
    }
    if command.value("content").is_some_and(|value| {
        value
            .get("forwarded")
            .is_some_and(|source| !source.is_null())
    }) {
        return Ok(Err(refusal(Failure::UnsupportedOperation)));
    }
    if let Some(source) = ForwardAddress::from_command(command)? {
        let destination = command.text("conversationID")?;
        if source.id.is_empty()
            || source.thread.is_empty()
            || source.conversation.is_empty()
            || source.deleted
            || command.object("content")?.value("quote").is_some()
        {
            return Ok(Err(failure("invalidRequest")));
        }
        if command
            .value("attachments")
            .is_some_and(|files| files.as_array().is_none_or(|files| !files.is_empty()))
            || !has_conversation(storage, source.conversation)?
            || !has_conversation(storage, destination)?
        {
            return Ok(Err(refusal(Failure::NotAuthorized)));
        }
    }
    let Some(attachments) = command.value("attachments") else {
        return Ok(Ok(()));
    };
    let conversation = command.text("conversationID")?;
    for attachment in attachments.as_array().ok_or(Error::Codec)? {
        let candidate = typed_attachment(attachment)?;
        let id = Fields::new(&candidate)?.text("id")?;
        let mut allowed = false;
        storage.uploaded_attachment(id.as_bytes(), conversation.as_bytes(), now, |bytes| {
            let stored = value::parse(bytes)
                .and_then(value::payload)
                .map_err(|_| Error::Codec)?;
            allowed = values_match(&typed_attachment(&stored)?, &candidate);
            Ok(())
        })?;
        if !allowed {
            return Ok(Err(refusal(Failure::NotAuthorized)));
        }
    }
    Ok(Ok(()))
}

fn typed_attachment(value: &Value) -> Result<Value, Error> {
    let fields = Fields::new(value)?;
    let mut typed = Map::new();
    for key in ["id", "name", "contentType"] {
        typed.insert(key.into(), fields.text(key)?.into());
    }
    for key in ["downloadURL", "thumbnailURL"] {
        if let Some(value) = fields.optional_text(key)? {
            typed.insert(key.into(), value.into());
        }
    }
    for key in ["byteSize", "width", "height"] {
        if let Some(value) = fields.integer(key)? {
            typed.insert(key.into(), value.into());
        }
    }
    Ok(Value::Object(typed))
}

pub(in crate::service_wire::host) fn birth(id: &str) -> OperationBirth {
    let id = id.strip_prefix("send:").unwrap_or(id);
    let Some(raw) = id.strip_prefix("op1:") else {
        return OperationBirth::Legacy;
    };
    let Some((instant, nonce)) = raw.split_once(':') else {
        return OperationBirth::Invalid;
    };
    if !uuid::Uuid::parse_str(nonce)
        .is_ok_and(|uuid| uuid.to_string().to_ascii_uppercase() == nonce)
    {
        return OperationBirth::Invalid;
    }
    match instant.parse::<i64>() {
        Ok(value) if value >= 0 && value.to_string() == instant => {
            OperationBirth::Timed(value as f64 / 1000.0)
        }
        _ => OperationBirth::Invalid,
    }
}

fn receipt(operation: Operation) -> Result<Value, OperationFailure> {
    match State::from_wire(operation.state.as_bytes()) {
        State::Succeeded if operation.result.is_some() => {
            operation.into_value().map_err(|_| provider_failure())
        }
        State::Succeeded => Err(failure("invalidResponse")),
        State::Failed => Err(operation
            .failure
            .unwrap_or_else(|| failure("internalFailure"))),
        _ => Err(failure("operationUnknown")),
    }
}

pub(in crate::service_wire::host) fn store_operation(
    storage: &mut Storage<'_>,
    operation: &Operation,
) -> Result<Completion, Error> {
    let unknown = self::operation(&operation.id, "unknown", None, None);
    storage.finish(
        operation.id.as_bytes(),
        &encode_operation(operation)?,
        &encode_operation(&unknown)?,
        LIMITS.operation_bytes,
    )
}

pub(in crate::service_wire::host) fn encode_operation(
    operation: &Operation,
) -> Result<Vec<u8>, Error> {
    operation.clone().encode().map_err(|_| Error::Codec)
}

pub(in crate::service_wire::host) fn decode_operation(bytes: &[u8]) -> Result<Operation, Error> {
    Operation::decode(bytes).map_err(|_| Error::Codec)
}

pub(in crate::service_wire::host) fn operation(
    id: &str,
    state: &str,
    result: Option<Value>,
    failure: Option<OperationFailure>,
) -> Operation {
    Operation {
        id: id.into(),
        state: state.into(),
        result,
        failure,
    }
}

pub(in crate::service_wire::host) fn storage_failure(error: Error) -> OperationFailure {
    match error {
        Error::Conflict => failure("operationConflict"),
        Error::Expired => failure("operationExpired"),
        Error::Unknown => failure("operationUnknown"),
        Error::Invalid => failure("invalidRequest"),
        Error::Overloaded => failure("overloaded"),
        Error::FrameTooLarge => failure("frameTooLarge"),
        _ => provider_failure(),
    }
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}
