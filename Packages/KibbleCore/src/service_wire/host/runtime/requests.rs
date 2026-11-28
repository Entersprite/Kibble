use super::{EmbeddedHost, Error, Generation, GoogleStart, Job, Owner, identity, now};
use crate::{
    channel::Failure as ChannelFailure,
    channel_host::Termination,
    channel_http::{
        ChannelSignals, CookieStore, CredentialUnavailable, Exit, GoogleRpc, WebChannelHttp,
    },
    service_wire::Request,
    service_wire::host::{
        BinaryReply, CommandDispatch, CommandOutcome, DirectoryRequest, DownloadDispatch,
        EndpointError, GoogleLiveSession, GoogleSubmitError, HistoryRequest, MessageLabelRequest,
        ProviderHandle, RequestStart, RosterRequest, Session, StarPageRequest, ThreadFollowRequest,
        UploadAdmission, UploadDispatch,
        call_driver::{JoinRequest, SignalDispatch, SignalRequest},
        call_sources::LinkRequest,
        encode_reply,
        linking::execution::{self, Outcome},
        provider::google::{
            blocked::BlockedRequest,
            drafts::DraftRequest,
            management::{ManagementRequest, mutation::ConversationWrite},
            people::PeopleRequest,
            scheduled::ScheduledRequest,
            search::SearchRequest,
        },
        teardown::{Start as TeardownStart, Teardown},
    },
};
use core::cell::RefCell;
use futures_util::{StreamExt, stream::FuturesUnordered};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use std::{boxed::Box, rc::Rc, string::String, vec::Vec};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot, watch};

type ResultFrame<T> = Result<T, EndpointError>;
pub type PendingRequest = PendingReply<Vec<u8>>;
pub type PendingBinaryRequest = PendingReply<BinaryReply>;

/// The embedding transport establishes this context outside the request frame.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestContext {
    pub principal: String,
    pub device: String,
    pub session: String,
    pub grants: Vec<String>,
    pub all_accounts: bool,
    pub can_link: bool,
}

impl RequestContext {
    pub(crate) fn with<T>(&self, call: impl FnOnce(Session<'_>) -> T) -> T {
        let grants: Vec<_> = self.grants.iter().map(String::as_str).collect();
        call(Session {
            principal: &self.principal,
            device: &self.device,
            session: &self.session,
            account_grants: &grants,
            all_accounts: self.all_accounts,
            can_link: self.can_link,
        })
    }
}

/// Dropping the response abandons the caller. Once handed off, provider-owned
/// work keeps its ticket and settles the ledger independently of that caller.
pub struct PendingReply<T>(oneshot::Receiver<ResultFrame<T>>);

impl<T> PendingReply<T> {
    pub fn try_next(&mut self) -> Result<Option<ResultFrame<T>>, Error> {
        match self.0.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(oneshot::error::TryRecvError::Empty) => Ok(None),
            Err(oneshot::error::TryRecvError::Closed) => Err(Error::Closed),
        }
    }
}

pub(super) struct Reply<T> {
    sender: oneshot::Sender<ResultFrame<T>>,
    _capacity: OwnedSemaphorePermit,
}

impl<T> Reply<T> {
    fn finish(self, frame: ResultFrame<T>) {
        let _ = self.sender.send(frame);
    }
}

impl EmbeddedHost {
    pub fn request(
        &self,
        bytes: Vec<u8>,
        context: RequestContext,
    ) -> Result<PendingRequest, Error> {
        self.queue_request(move |owner, reply| owner.request(&bytes, &context, reply))
    }

    pub fn binary_request(
        &self,
        header: Vec<u8>,
        body: Vec<u8>,
        context: RequestContext,
    ) -> Result<PendingBinaryRequest, Error> {
        self.queue_request(move |owner, reply| {
            if !reply.sender.is_closed() {
                reply.finish(context.with(|context| {
                    owner
                        .host
                        .borrow_mut()
                        .binary(&header, &body, context, now())
                }));
            }
        })
    }

    /// A private platform continuation, admitted independently of client frames.
    pub fn call_signaling(
        &self,
        input: SignalRequest,
        body: Vec<u8>,
    ) -> Result<PendingBinaryRequest, Error> {
        self.queue_request(move |owner, reply| {
            if reply.sender.is_closed() {
                return;
            }
            let admitted = owner.host.borrow_mut().admit_signal(input, body);
            match admitted {
                Ok(job) => {
                    let key = identity(job.account());
                    owner.enqueue_provider(&key, ProviderWork::Signal(Box::new(job), reply));
                }
                Err(error) => reply.finish(Err(error)),
            }
        })
    }

    fn queue_request<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Owner, Reply<T>) + Send + 'static,
    ) -> Result<PendingReply<T>, Error> {
        let capacity = self
            .requests
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let (sender, receive) = oneshot::channel();
        let reply = Reply {
            sender,
            _capacity: capacity,
        };
        self.send(Job::Run(Box::new(move |owner| operation(owner, reply))))?;
        Ok(PendingReply(receive))
    }
}

impl Owner {
    fn request(&mut self, bytes: &[u8], context: &RequestContext, reply: Reply<Vec<u8>>) {
        if reply.sender.is_closed() {
            return;
        }
        let start =
            context.with(|context| self.host.borrow_mut().start_request(bytes, context, now()));
        let effect = match start {
            Ok(RequestStart::Reply(frame)) => return reply.finish(Ok(frame)),
            Ok(RequestStart::SetAccountEnabled(request)) => {
                return self.set_account_enabled(request, context, reply);
            }
            Ok(RequestStart::RunAccountLink(request)) => {
                return self.run_account_link(request, context, reply);
            }
            Ok(RequestStart::RunAccountCleanup(request)) => {
                return self.run_account_cleanup(request, context, reply);
            }
            Ok(RequestStart::Dispatch(dispatch)) => Effect::Command(dispatch),
            Ok(RequestStart::LoadMembers(job)) => Effect::Roster(job),
            Ok(RequestStart::LoadHistory(job)) => Effect::History(job),
            Ok(RequestStart::LoadDirectory(job)) => Effect::Directory(job),
            Ok(RequestStart::SetThreadFollowed(job)) => Effect::ThreadFollow(job),
            Ok(RequestStart::MessageLabels(job)) => Effect::MessageLabels(job),
            Ok(RequestStart::LoadStars(job)) => Effect::Stars(job),
            Ok(RequestStart::SearchMessages(job)) => Effect::Search(job),
            Ok(RequestStart::ReadPeople(job)) => Effect::People(job),
            Ok(RequestStart::Management(job)) => Effect::Management(job),
            Ok(RequestStart::MeetingLink(job)) => Effect::MeetingLink(job),
            Ok(RequestStart::MeetingJoin(job)) => Effect::MeetingJoin(job),
            Ok(RequestStart::WriteConversation(job)) => Effect::ConversationWrite(job),
            Ok(RequestStart::SyncedDrafts(job)) => Effect::Drafts(job),
            Ok(RequestStart::Scheduled(job)) => Effect::Scheduled(job),
            Ok(RequestStart::Blocked(job)) => Effect::Blocked(job),
            Ok(RequestStart::WaitQuery(wait)) => {
                self.waiters.spawn_local(async move {
                    let mut reply = reply;
                    tokio::select! {
                        _ = reply.sender.closed() => {},
                        frame = wait.finish() => reply.finish(frame),
                    }
                });
                return;
            }
            Ok(RequestStart::WaitTypingPolicy(wait)) => {
                self.waiters.spawn_local(async move {
                    let mut reply = reply;
                    tokio::select! {
                        _ = reply.sender.closed() => {},
                        frame = wait.finish() => reply.finish(frame),
                    }
                });
                return;
            }
            Ok(RequestStart::WaitCallState(wait)) => {
                self.waiters.spawn_local(async move {
                    let mut reply = reply;
                    tokio::select! {
                        _ = reply.sender.closed() => {},
                        frame = wait.finish() => reply.finish(frame),
                    }
                });
                return;
            }
            Ok(RequestStart::WaitCallCommand(wait)) => {
                let host = self.host.clone();
                self.waiters.spawn_local(async move {
                    let mut reply = reply;
                    if let Some(frame) = wait.finish(&host, reply.sender.closed()).await {
                        reply.finish(frame);
                    }
                });
                return;
            }
            Ok(RequestStart::Download { reply, dispatch }) => Effect::Download(dispatch, reply),
            Ok(RequestStart::BeginUpload(job)) => Effect::AdmitUpload(job),
            Ok(RequestStart::FinalizeUpload(job)) => Effect::FinalizeUpload(job),
            Ok(RequestStart::CancelTransfer(cancel)) => {
                let host = self.host.clone();
                self.waiters
                    .spawn_local(async move { reply.finish(cancel.finish(&host).await) });
                return;
            }
            Ok(RequestStart::WaitUpload(wait)) => {
                self.waiters.spawn_local(async move {
                    let mut reply = reply;
                    tokio::select! {
                        _ = reply.sender.closed() => {},
                        frame = wait.finish() => reply.finish(frame),
                    }
                });
                return;
            }
            Err(error) => return reply.finish(Err(error)),
        };
        let key = identity(effect.account());
        self.enqueue_provider(
            &key,
            ProviderWork::Client(ProviderRequest { effect, reply }),
        );
    }

    fn enqueue_provider(&self, key: &str, effect: ProviderWork) {
        let Some(provider) = self.providers.get(key) else {
            effect.withhold(&self.host);
            return;
        };
        if let Err(error) = provider.effects.try_send(effect) {
            error.into_inner().withhold(&self.host);
        }
    }

    fn run_account_link(
        &mut self,
        request: Request,
        context: &RequestContext,
        reply: Reply<Vec<u8>>,
    ) {
        let admitted = context.with(|context| {
            self.host
                .borrow_mut()
                .authorize_link_execution(&request, context, now())
        });
        let key = match admitted {
            Ok((_, Some(result))) => return reply.finish(encode_reply(request.header, Ok(result))),
            Ok((key, None)) => key,
            Err(error) => return reply.finish(encode_reply(request.header, Err(error))),
        };
        let cancel = request.operation == "cancelAccountLink";
        let running = self.host.borrow().link_work.active.get(&key).map(|active| {
            if cancel {
                active.cancel.send_replace(true);
            }
            active.outcome.clone()
        });
        let outcome = match running {
            Some(outcome) if cancel => outcome,
            Some(_) => {
                return reply.finish(encode_reply(
                    request.header,
                    Err(super::super::refusal(crate::service::Failure::Overloaded)),
                ));
            }
            None => self.spawn_link(key, cancel),
        };
        self.reply_after(request, reply, outcome);
    }

    fn reply_after(
        &mut self,
        request: Request,
        reply: Reply<Vec<u8>>,
        mut outcome: watch::Receiver<Option<Outcome>>,
    ) {
        self.waiters.spawn_local(async move {
            let mut reply = reply;
            tokio::select! {
                _ = reply.sender.closed() => {},
                result = outcome.wait_for(Option::is_some) => {
                    let result = result.ok().and_then(|outcome| outcome.clone())
                        .unwrap_or_else(|| Err(super::super::refusal(crate::service::Failure::Overloaded)));
                    reply.finish(encode_reply(request.header, result));
                }
            }
        });
    }

    pub(super) fn restore_links(&mut self, expired_capture_only: bool) {
        let pending = {
            let mut host = self.host.borrow_mut();
            if !host.link_work.enabled {
                return;
            }
            host.resumable_links(now(), expired_capture_only)
                .unwrap_or_default()
        };
        for (key, cancel) in pending {
            let allowed = {
                let host = self.host.borrow();
                host.link_work.active.len() < super::MAILBOX_CAPACITY
                    && !host.link_work.active.contains_key(&key)
            };
            if allowed {
                self.spawn_link(key, cancel);
            }
        }
    }

    fn spawn_link(&mut self, key: String, cancel: bool) -> watch::Receiver<Option<Outcome>> {
        let host = self.host.clone();
        let (cancellation, response, outcome) =
            host.borrow_mut().link_work.claim(key.clone(), cancel);
        self.waiters.spawn_local(async move {
            let result = execution::drive(&host, &key, cancellation).await;
            host.borrow_mut().link_work.finished(&key);
            response.send_replace(Some(result));
        });
        outcome
    }

    fn run_account_cleanup(
        &mut self,
        request: Request,
        context: &RequestContext,
        reply: Reply<Vec<u8>>,
    ) {
        let start = context.with(|context| {
            self.host
                .borrow_mut()
                .start_teardown(&request, context, now())
        });
        let outcome = match start {
            Ok(TeardownStart::Summary(result)) => {
                return reply.finish(encode_reply(request.header, Ok(result)));
            }
            Ok(TeardownStart::Run(job)) => self.spawn_teardown(job),
            Ok(TeardownStart::Join(key)) => self
                .host
                .borrow()
                .teardowns
                .get(&key)
                .expect("admitted active cleanup")
                .clone(),
            Err(error) => return reply.finish(encode_reply(request.header, Err(error))),
        };
        self.reply_after(request, reply, outcome);
    }

    pub(super) fn restore_teardowns(&mut self) {
        let recovered = self
            .host
            .borrow_mut()
            .recover_teardowns()
            .unwrap_or_default();
        for job in recovered {
            self.spawn_teardown(job);
        }
    }

    pub(super) fn recover_authentication_losses(&mut self) {
        let pending = core::mem::take(&mut self.host.borrow_mut().authentication_losses);
        for job in pending.into_values() {
            self.spawn_teardown(job);
        }
    }

    fn spawn_teardown(&mut self, job: Teardown) -> watch::Receiver<Option<Outcome>> {
        let host = self.host.clone();
        let key = job.key();
        let (response, outcome) = watch::channel(None);
        {
            let mut host = host.borrow_mut();
            host.authentication_losses.remove(&key);
            host.teardowns.insert(key.clone(), outcome.clone());
        }
        self.waiters.spawn_local(async move {
            let result = job.run(&host).await;
            host.borrow_mut().teardowns.remove(&key);
            response.send_replace(Some(result));
        });
        outcome
    }

    fn set_account_enabled(
        &mut self,
        request: Request,
        context: &RequestContext,
        reply: Reply<Vec<u8>>,
    ) {
        let result = context.with(|context| {
            self.host
                .borrow_mut()
                .set_account_enabled(&request, context, now())
        });
        let (key, enabled, summary) = match result {
            Ok(change) => change,
            Err(error) => return reply.finish(encode_reply(request.header, Err(error))),
        };
        let Some(provider) = (!enabled).then(|| self.providers.remove(&key)).flatten() else {
            return reply.finish(encode_reply(request.header, Ok(summary)));
        };

        let host = self.host.clone();
        let (finished, draining) = watch::channel(());
        host.borrow_mut().disabling.insert(key.clone(), draining);
        provider.cancel.send_replace(true);
        self.waiters.spawn_local(async move {
            let _ = provider.task.await;
            let result = host
                .borrow_mut()
                .finish_account_disable(&key)
                .map(|()| summary);
            finished.send_replace(());
            reply.finish(encode_reply(request.header, result));
        });
    }
}

enum Effect {
    Command(CommandDispatch),
    Roster(RosterRequest),
    History(HistoryRequest),
    Directory(DirectoryRequest),
    ThreadFollow(ThreadFollowRequest),
    MessageLabels(Box<MessageLabelRequest>),
    Stars(StarPageRequest),
    Search(Box<SearchRequest>),
    People(Box<PeopleRequest>),
    Management(Box<ManagementRequest>),
    MeetingLink(Box<LinkRequest>),
    MeetingJoin(Box<JoinRequest>),
    ConversationWrite(Box<ConversationWrite>),
    Drafts(Box<DraftRequest>),
    Scheduled(Box<ScheduledRequest>),
    Blocked(Box<BlockedRequest>),
    Download(DownloadDispatch, Vec<u8>),
    AdmitUpload(Box<UploadAdmission>),
    FinalizeUpload(Box<UploadDispatch>),
}

impl Effect {
    fn account(&self) -> &str {
        match self {
            Self::Command(job) => job.account_id(),
            Self::Roster(job) => job.account_id(),
            Self::History(job) => job.account_id(),
            Self::Directory(job) => job.account_id(),
            Self::ThreadFollow(job) => job.account_id(),
            Self::MessageLabels(job) => job.account_id(),
            Self::Stars(job) => job.account_id(),
            Self::Search(job) => job.account_id(),
            Self::People(job) => job.account_id(),
            Self::Management(job) => job.account_id(),
            Self::MeetingLink(job) => job.account_id(),
            Self::MeetingJoin(job) => job.account_id(),
            Self::ConversationWrite(job) => job.account_id(),
            Self::Drafts(job) => job.account_id(),
            Self::Scheduled(job) => job.account_id(),
            Self::Blocked(job) => job.account_id(),
            Self::Download(job, _) => job.account_id(),
            Self::AdmitUpload(job) => job.account_id(),
            Self::FinalizeUpload(job) => job.account_id(),
        }
    }

    fn belongs_to(&self, provider: &ProviderHandle) -> bool {
        match self {
            Self::Command(job) => job.belongs_to(provider),
            Self::Roster(job) => job.belongs_to(provider),
            Self::History(job) => job.belongs_to(provider),
            Self::Directory(job) => job.belongs_to(provider),
            Self::ThreadFollow(job) => job.belongs_to(provider),
            Self::MessageLabels(job) => job.belongs_to(provider),
            Self::Stars(job) => job.belongs_to(provider),
            Self::Search(job) => job.belongs_to(provider),
            Self::People(job) => job.belongs_to(provider),
            Self::Management(job) => job.belongs_to(provider),
            Self::MeetingLink(job) => job.belongs_to(provider),
            Self::MeetingJoin(job) => job.belongs_to(provider),
            Self::ConversationWrite(job) => job.belongs_to(provider),
            Self::Drafts(job) => job.belongs_to(provider),
            Self::Scheduled(job) => job.belongs_to(provider),
            Self::Blocked(job) => job.belongs_to(provider),
            Self::Download(job, _) => job.belongs_to(provider),
            Self::AdmitUpload(job) => job.belongs_to(provider),
            Self::FinalizeUpload(job) => job.belongs_to(provider),
        }
    }
}

pub(super) enum ProviderWork {
    Client(ProviderRequest),
    Signal(Box<SignalDispatch>, Reply<BinaryReply>),
}

impl ProviderWork {
    fn withhold(self, host: &RefCell<super::ControlHost>) {
        match self {
            Self::Client(client) => client.withhold(host),
            Self::Signal(_, reply) => reply.finish(Err(EndpointError::Refused(
                crate::service::Failure::Overloaded,
            ))),
        }
    }

    async fn run<C: CookieStore>(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        mut cookies: SharedCookies<C>,
        shutdown: watch::Receiver<bool>,
    ) {
        match self {
            Self::Client(client) => client.run(scope, api, cookies, shutdown).await,
            Self::Signal(job, reply) => {
                if !reply.sender.is_closed() {
                    let result = job
                        .run(scope.host, scope.provider, api, &mut cookies, shutdown)
                        .await;
                    reply.finish(result);
                }
            }
        }
    }
}

pub(super) struct ProviderRequest {
    effect: Effect,
    reply: Reply<Vec<u8>>,
}

impl ProviderRequest {
    fn withhold(self, host: &RefCell<super::ControlHost>) {
        let frame = match self.effect {
            Effect::Command(job) => host
                .borrow_mut()
                .complete_command(job, CommandOutcome::NotSubmitted),
            Effect::Roster(job) => job.withhold(),
            Effect::History(job) => job.withhold(),
            Effect::Directory(job) => job.withhold(),
            Effect::ThreadFollow(job) => job.withhold(),
            Effect::MessageLabels(job) => job.withhold(),
            Effect::Stars(job) => job.withhold(),
            Effect::Search(job) => job.withhold(),
            Effect::People(job) => job.withhold(),
            Effect::Management(job) => job.withhold(),
            Effect::MeetingLink(job) => job.withhold(),
            Effect::MeetingJoin(job) => job.withhold(host),
            Effect::ConversationWrite(job) => job.withhold(),
            Effect::Drafts(job) => job.withhold(),
            Effect::Scheduled(job) => job.withhold(),
            Effect::Blocked(job) => job.withhold(),
            Effect::Download(job, _) => host.borrow_mut().withhold_download(job),
            Effect::AdmitUpload(job) => job.withhold(),
            Effect::FinalizeUpload(job) => host.borrow_mut().withhold_upload(*job),
        };
        self.reply.finish(frame);
    }

    async fn run<C: CookieStore>(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        mut cookies: SharedCookies<C>,
        shutdown: watch::Receiver<bool>,
    ) {
        let connected = scope
            .host
            .borrow()
            .account_databases
            .get(&scope.provider.account)
            .and_then(|binding| binding.runtime.as_ref())
            .is_some_and(super::Status::can_dispatch);
        if !connected
            || (self.reply.sender.is_closed()
                && !matches!(self.effect, Effect::History(_) | Effect::Directory(_)))
            || *shutdown.borrow()
            || !self.effect.belongs_to(scope.provider)
        {
            self.withhold(scope.host);
            return;
        }
        let frame = match self.effect {
            Effect::Command(job) => scope
                .submit_command(api, &mut cookies, shutdown, job, now)
                .await
                .map_err(|error| match error {
                    GoogleSubmitError::Endpoint(error) => error,
                    _ => EndpointError::Refused(crate::service::Failure::Overloaded),
                }),
            Effect::Roster(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown) => reply.finish(frame),
                }
                return;
            }
            Effect::Download(job, descriptor) => {
                self.reply.finish(Ok(descriptor));
                let _ = scope
                    .run_download(api, &mut cookies, shutdown, job, now)
                    .await;
                return;
            }
            Effect::History(job) => {
                let mut metadata_cookies = cookies.share();
                job.run(scope, api, &mut cookies, &mut metadata_cookies, shutdown)
                    .await
            }
            Effect::Directory(job) => job.run(scope, api, &mut cookies, shutdown).await,
            Effect::Stars(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown) => reply.finish(frame),
                }
                return;
            }
            Effect::Search(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown) => reply.finish(frame),
                }
                return;
            }
            Effect::People(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown) => reply.finish(frame),
                }
                return;
            }
            Effect::Management(job) if job.is_write() => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::Management(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown, || true) => reply.finish(frame),
                }
                return;
            }
            Effect::ConversationWrite(job) => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::MeetingLink(job) if job.settles() => job.run(api, &mut cookies, shutdown).await,
            Effect::MeetingLink(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(api, &mut cookies, shutdown) => reply.finish(frame),
                }
                return;
            }
            Effect::MeetingJoin(job) => {
                let mut reply = self.reply;
                let JoinRequest {
                    wait,
                    prepare,
                    _permit,
                } = *job;
                let frame = {
                    let mut retired = shutdown.clone();
                    let waiting = async {
                        let mut finished =
                            core::pin::pin!(wait.finish(scope.host, reply.sender.closed()));
                        tokio::select! {
                            biased;
                            frame = &mut finished => frame,
                            _ = retired.wait_for(|stopped| *stopped) => {
                                scope.host.borrow_mut().calls.retire(scope.provider);
                                finished.await
                            }
                        }
                    };
                    let mut waiting = core::pin::pin!(waiting);
                    let prepared = async {
                        let _permit = _permit;
                        prepare.run(scope, api, &mut cookies, shutdown).await;
                    };
                    tokio::select! {
                        biased;
                        frame = &mut waiting => frame,
                        () = prepared => waiting.await,
                    }
                };
                if let Some(frame) = frame {
                    reply.finish(frame);
                }
                return;
            }
            Effect::MessageLabels(job) => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::Drafts(job) if job.is_write() => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::Drafts(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown, || true) => reply.finish(frame),
                }
                return;
            }
            Effect::Scheduled(job) if job.is_write() => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::Scheduled(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown, || true) => reply.finish(frame),
                }
                return;
            }
            Effect::Blocked(job) if job.is_write() => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::Blocked(job) => {
                let mut reply = self.reply;
                tokio::select! {
                    biased;
                    _ = reply.sender.closed() => {},
                    frame = job.run(scope, api, &mut cookies, shutdown, || true) => reply.finish(frame),
                }
                return;
            }
            Effect::ThreadFollow(job) => {
                job.run(scope, api, &mut cookies, shutdown, || {
                    !self.reply.sender.is_closed()
                })
                .await
            }
            Effect::AdmitUpload(job) => {
                scope
                    .admit_upload(api, &mut cookies, shutdown, job, now)
                    .await
            }
            Effect::FinalizeUpload(job) => {
                scope
                    .run_upload(api, &mut cookies, shutdown, job, now)
                    .await
            }
        };
        self.reply.finish(frame);
    }
}

impl Generation {
    pub(super) async fn drive<C: CookieStore>(
        self,
        start: GoogleStart,
        transport: WebChannelHttp,
        cookies: C,
        cancel: watch::Sender<bool>,
        signals: ChannelSignals,
        mut effects: mpsc::Receiver<ProviderWork>,
    ) {
        let shutdown = signals.shutdown.clone();
        let cookies = SharedCookies(Rc::new(RefCell::new(cookies)));
        let mut live_cookies = cookies.share();
        let (rejected, mut authentication) = watch::channel(false);
        let api = transport
            .rpc(start.api_key.clone())
            .with_batch(start.batch)
            .with_people_key(start.punctual_key)
            .observe_authentication_loss(rejected);
        let scope = GoogleLiveSession {
            host: &self.host,
            provider: &self.provider,
            api_key: &start.api_key,
            xsrf_token: start.xsrf_token.as_deref(),
        };
        let mut active = FuturesUnordered::new();
        let mut authentication_lost = false;
        {
            let live =
                scope.run_synchronized_using(&transport, &api, &mut live_cookies, signals, now);
            let mut live = core::pin::pin!(live);
            let activity = self
                .activity
                .run(&scope, &api, cookies.share(), shutdown.clone());
            let mut activity = core::pin::pin!(activity);
            let typing = self
                .typing
                .run(&scope, &api, cookies.share(), shutdown.clone());
            let mut typing = core::pin::pin!(typing);
            let presence = async {
                if let Some(presence) = &self.presence {
                    presence
                        .run(&scope, &api, cookies.share(), shutdown.clone())
                        .await;
                } else {
                    core::future::pending::<()>().await;
                }
            };
            let mut presence = core::pin::pin!(presence);
            let discovery = async {
                if let Some(discovery) = &self.discovery {
                    discovery
                        .run(&scope, &api, cookies.share(), shutdown.clone())
                        .await;
                } else {
                    core::future::pending::<()>().await;
                }
            };
            let mut discovery = core::pin::pin!(discovery);
            let history_refill = async {
                if let Some(refill) = &self.history_refill {
                    refill
                        .run(
                            &scope,
                            &api,
                            cookies.share(),
                            self.activity.connection.clone(),
                            self.activity.desired.clone(),
                            shutdown.clone(),
                        )
                        .await;
                } else {
                    core::future::pending::<()>().await;
                }
            };
            let mut history_refill = core::pin::pin!(history_refill);
            let directory_refresh = super::super::provider::google::directory_query::reconcile(
                &scope,
                &api,
                cookies.share(),
                self.directory_refresh.clone(),
                self.activity.connection.clone(),
                shutdown.clone(),
            );
            let mut directory_refresh = core::pin::pin!(directory_refresh);
            let people_key = api.resolve_people_key(cookies.share(), shutdown.clone());
            let mut people_key = core::pin::pin!(people_key);
            let mut people_resolved = false;
            let incoming = super::super::call_sources::incoming::run(
                &scope,
                &api,
                cookies.share(),
                shutdown.clone(),
            );
            let mut incoming = core::pin::pin!(incoming);
            let mut incoming_finished = false;
            loop {
                tokio::select! {
                    result = &mut live => {
                        authentication_lost = matches!(result,
                            Ok(Exit::Terminated(Termination::Channel(ChannelFailure::HttpStatus(401)))));
                        if !matches!(result, Ok(Exit::Cancelled))
                            && std::env::var_os("KIBBLE_NATIVE_STARTUP_DIAGNOSTICS").is_some()
                        {
                            use std::io::Write as _;
                            // The result contains bounded error categories and HTTP status only.
                            let _ = writeln!(std::io::stderr().lock(), "Kibble native provider: {result:?}");
                        }
                        break;
                    }
                    _ = authentication.wait_for(|rejected| *rejected) => break,
                    _ = &mut activity => break,
                    _ = &mut typing => break,
                    _ = &mut presence => break,
                    _ = &mut discovery => break,
                    _ = &mut history_refill => break,
                    _ = &mut directory_refresh => break,
                    _ = &mut people_key, if !people_resolved => people_resolved = true,
                    _ = &mut incoming, if !incoming_finished => incoming_finished = true,
                    effect = effects.recv() => {
                        let Some(effect) = effect else { break };
                        active.push(effect.run(&scope, &api, cookies.share(), shutdown.clone()));
                    }
                    _ = active.next(), if !active.is_empty() => {
                        let current = self.host.borrow().account_databases.get(&self.provider.account)
                            .and_then(|binding| binding.provider);
                        if current != Some(self.provider.ticket) { break; }
                    }
                }
            }
        }
        if authentication_lost || *authentication.borrow() {
            self.host
                .borrow_mut()
                .lose_provider_authentication(&self.provider);
        }
        cancel.send_replace(true);
        effects.close();
        while let Ok(effect) = effects.try_recv() {
            effect.withhold(&self.host);
        }
        while active.next().await.is_some() {}
        // The provider binding outlives its poll and all admitted operations.
    }
}

/// Cookie methods return before any HTTP await. Share that synchronous jar on
/// the existing executor so reads and responses see the same rotations.
struct SharedCookies<C>(Rc<RefCell<C>>);

impl<C> Clone for SharedCookies<C> {
    fn clone(&self) -> Self {
        self.share()
    }
}

impl<C> SharedCookies<C> {
    fn share(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<C: CookieStore> CookieStore for SharedCookies<C> {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable> {
        self.0.borrow_mut().cookie_header(url)
    }

    fn absorb(&mut self, url: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        self.0.borrow_mut().absorb(url, fields)
    }
}
