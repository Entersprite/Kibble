mod followed;
pub(super) mod transcript;
mod wire;

use super::{GoogleLiveSession, ProviderDelivery, message_read::group, writes::topic_id};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request, Version,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, RequestStart, Session, journal,
            projection::{has_conversation, resource_statuses},
            provider::{
                commands::until_deadline,
                fields::Fields as DomainFields,
                message,
                query::{PendingQuery, QueryCompletion, QueryResult},
            },
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
    storage::{Error, JournalPage, Storage},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use tokio::sync::watch;
use wire::{Page, list_messages, read_followed};

/// A history query on a verified provider generation. An authoritative
/// thread page can reconcile missing rows.
pub struct HistoryRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    target: Target,
    result: QueryCompletion,
    _permit: Arc<()>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Target {
    Thread {
        conversation: String,
        thread: String,
    },
    Transcript {
        conversation: String,
        before: Option<String>,
    },
    Followed,
}

#[derive(Default)]
pub(in crate::service_wire::host) struct HistoryReads(BTreeMap<Target, PendingQuery>);

impl Target {
    fn conversation(&self) -> Option<&str> {
        match self {
            Self::Thread { conversation, .. } | Self::Transcript { conversation, .. } => {
                Some(conversation)
            }
            Self::Followed => None,
        }
    }

    fn thread(&self) -> Option<&str> {
        match self {
            Self::Thread { thread, .. } => Some(thread),
            _ => None,
        }
    }

    fn key(&self) -> Self {
        match self {
            Self::Thread {
                conversation,
                thread,
            } => Self::Thread {
                conversation: identity(conversation),
                thread: identity(thread),
            },
            Self::Transcript {
                conversation,
                before,
            } => Self::Transcript {
                conversation: identity(conversation),
                before: before.as_deref().map(identity),
            },
            Self::Followed => Self::Followed,
        }
    }

    fn decode(request: &Request) -> Result<Self, OperationFailure> {
        if request.operation == "loadFollowedThreads" {
            return request
                .payload
                .is_object()
                .then_some(Self::Followed)
                .ok_or_else(invalid_request);
        }
        let conversation = identifier(&request.payload["conversationID"])?;
        if group(conversation).is_none() {
            return Err(invalid_request());
        }
        if request.operation == "loadThread" {
            return Ok(Self::Thread {
                conversation: conversation.into(),
                thread: identifier(&request.payload["threadID"])?.into(),
            });
        }
        let cursor = &request.payload["cursor"];
        let before = (!cursor.is_null())
            .then(|| identifier(cursor).map(String::from))
            .transpose()?;
        Ok(Self::Transcript {
            conversation: conversation.into(),
            before,
        })
    }
}

impl HistoryRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, now)?;
        Self::admit_target(host, provider, request, Target::decode(request)?)
    }

    fn admit_target(
        host: &mut ControlHost,
        provider: ProviderHandle,
        request: &Request,
        target: Target,
    ) -> Result<RequestStart, OperationFailure> {
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        if let Some(conversation) = target.conversation() {
            require_conversation(binding, conversation)?;
        }
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let channel = runtime
            .channel_changes()
            .borrow()
            .map(|link| link.channel)
            .ok_or_else(overloaded)?;
        let key = target.key();
        if let Some(waiter) = runtime
            .histories
            .0
            .get(&key)
            .and_then(|query| query.join(channel, request))
        {
            return Ok(RequestStart::WaitQuery(waiter));
        }
        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let (pending, result) = PendingQuery::start(channel);
        runtime.histories.0.retain(|_, query| query.is_active());
        runtime.histories.0.insert(key, pending);
        Ok(RequestStart::LoadHistory(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            target,
            result,
            _permit: permit,
        }))
    }

    pub(in crate::service_wire::host) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, owner: &ProviderHandle) -> bool {
        self.provider.account == owner.account && self.provider.ticket == owner.ticket
    }

    pub(in crate::service_wire::host) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        self.reply(Err(overloaded()))
    }

    pub(in crate::service_wire::host) async fn run(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        metadata_cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Vec<u8>, EndpointError> {
        let result = self
            .run_load(scope, api, cookies, metadata_cookies, shutdown)
            .await;
        self.reply(result)
    }

    async fn run_load(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        metadata_cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) -> QueryResult {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            let (_, binding) = self.binding(&mut host)?;
            binding
                .runtime
                .as_ref()
                .map(|runtime| runtime.channel_changes())
                .ok_or_else(overloaded)
        })();
        let request_shutdown = shutdown.clone();
        match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => Err(overloaded()),
                _ = connection.wait_for(|current| current.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
                result = self.load(scope, api, cookies, metadata_cookies, request_shutdown) => result,
            },
        }
    }

    fn reply(self, result: QueryResult) -> Result<Vec<u8>, EndpointError> {
        self.result.finish(self.header, result)
    }

    fn binding<'a>(
        &self,
        host: &'a mut ControlHost,
    ) -> Result<(crate::service_wire::host::Record, &'a mut Binding), OperationFailure> {
        if self.deadline.is_some_and(|deadline| deadline <= now()) {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        let (record, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let current = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel));
        if current != Some(self.channel) {
            return Err(overloaded());
        }
        if let Some(conversation) = self.target.conversation() {
            require_conversation(binding, conversation)?;
        }
        Ok((record, binding))
    }

    async fn load(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        metadata_cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Value, OperationFailure> {
        for _ in 0..3 {
            let (baseline, inputs) = {
                let mut host = scope.host().map_err(|_| overloaded())?;
                let (record, binding) = self.binding(&mut host)?;
                binding
                    .database
                    .read(|storage| {
                        let inputs = match &self.target {
                            Target::Transcript {
                                conversation,
                                before,
                            } => Some(transcript::inputs(
                                storage,
                                conversation,
                                before.as_deref(),
                                binding
                                    .runtime
                                    .as_ref()
                                    .map(|status| &status.search_anchors),
                            )?),
                            _ => None,
                        };
                        Ok((journal::checkpoint(storage, &record.id)?, inputs))
                    })
                    .map_err(|error| match error {
                        Error::Invalid => invalid_request(),
                        _ => provider_failure(),
                    })?
            };
            let page = match &self.target {
                Target::Transcript { conversation, .. } => {
                    transcript::load(
                        scope,
                        api,
                        cookies,
                        shutdown.clone(),
                        conversation,
                        inputs.ok_or_else(provider_failure)?,
                    )
                    .await?
                }
                Target::Thread {
                    conversation,
                    thread,
                } => {
                    Self::load_thread(
                        scope,
                        api,
                        cookies,
                        metadata_cookies,
                        shutdown.clone(),
                        conversation,
                        thread,
                    )
                    .await?
                }
                Target::Followed => followed::load(scope, api, cookies, shutdown.clone()).await?,
            };
            if let Some(reply) = self.commit(scope, &baseline, page)? {
                return Ok(reply);
            }
        }
        Err(overloaded())
    }

    async fn load_thread(
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        metadata_cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        conversation: &str,
        thread: &str,
    ) -> Result<Page, OperationFailure> {
        let topic = topic_id(conversation, thread).ok_or_else(invalid_request)?;
        let (mut page, followed) = tokio::try_join!(
            list_messages(
                scope,
                api,
                cookies,
                shutdown.clone(),
                &topic,
                conversation,
                thread,
            ),
            async {
                Ok(read_followed(scope, api, metadata_cookies, shutdown.clone(), &topic).await)
            }
        )?;
        if let Some(followed) = followed {
            page.events.push(super::activity::thread_fact(
                conversation,
                thread,
                json!({"type":"followed","followed":followed}),
            ));
        }
        Ok(page)
    }

    fn commit(
        &self,
        scope: &GoogleLiveSession<'_>,
        baseline: &EventCursor,
        mut page: Page,
    ) -> Result<Option<Value>, OperationFailure> {
        let mut host = scope.host().map_err(|_| overloaded())?;
        let (record, binding) = self.binding(&mut host)?;
        let is_followed = self.target == Target::Followed;
        let valid = binding
            .database
            .read(|storage| {
                if !self.snapshot_is_current(storage, baseline, &page)? {
                    return Ok(false);
                }
                if is_followed {
                    followed::retain_visible(storage, &mut page)?;
                    if resource_statuses(storage)?
                        .iter()
                        .any(|status| status["resource"] == "followedThreads")
                    {
                        page.events.push(json!({"type":"resourceSyncChanged",
                            "syncStatus":{"resource":"followedThreads","phase":"ready"}}));
                    }
                }
                let mut retained = Vec::with_capacity(page.messages.len());
                for row in page.messages.drain(..) {
                    let identity = message::identity(DomainFields::new(&row)?)?;
                    if !storage.cleared_history(&identity)? {
                        retained.push(row);
                    }
                }
                page.messages = retained;
                Ok(true)
            })
            .map_err(|_| provider_failure())?;
        if !valid {
            return Ok(None);
        }

        let mut events = vec![json!({"type":"historyLoaded","history":{
            "messages": page.messages,
            "conversationID": self.target.conversation(),
            "threadID": self.target.thread(),
            "isComplete": page.complete,
            "keepsReactions": is_followed
        }})];
        events.append(&mut page.events);
        let frames = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| provider_failure())?;
        let frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-history:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            &self.provider,
            &ProviderDelivery {
                id: &id,
                events: &frames,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now(),
        )
        .map_err(|_| provider_failure())?;
        if is_followed {
            return Ok(Some(Value::Array(page.messages)));
        }
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let cursor = binding
            .database
            .read(|storage| journal::checkpoint(storage, &record.id))
            .map_err(|_| provider_failure())?;
        Ok(Some(json!({
            "messages":page.messages, "isComplete":page.complete,
            "checkpoint":{"accountID":cursor.account_id,"streamID":cursor.stream_id,"sequence":cursor.sequence.to_string()}
        })))
    }

    fn snapshot_is_current(
        &self,
        storage: &Storage<'_>,
        baseline: &EventCursor,
        page: &Page,
    ) -> Result<bool, Error> {
        let end = journal::checkpoint(storage, &baseline.account_id)?;
        if end.stream_id != baseline.stream_id {
            return Ok(false);
        }
        let mut affected = false;
        let progress =
            storage.read_journal(Some(baseline.sequence), end.sequence, 256, |_, body| {
                let event: Value = serde_json::from_slice(body).map_err(|_| Error::Codec)?;
                affected |= self.affects_history(&event, page);
                Ok(())
            })?;
        Ok(!affected
            && matches!(
                progress,
                JournalPage::Replay {
                    has_more: false,
                    ..
                }
            ))
    }

    fn affects_history(&self, event: &Value, page: &Page) -> bool {
        let conversation = |value: &Value| {
            if let Some(id) = self.target.conversation() {
                matches_id(value, id)
            } else {
                value.as_str().is_some_and(|id| {
                    page.events
                        .iter()
                        .any(|fact| matches_id(&fact["conversationID"], id))
                })
            }
        };
        let thread = |value: &Value| self.target.thread().is_none_or(|id| matches_id(value, id));
        let includes_message = |value: &Value| {
            value.as_str().is_some_and(|id| {
                page.messages
                    .iter()
                    .any(|message| matches_id(&message["id"], id))
            })
        };
        match event["type"].as_str() {
            Some("conversationsChanged" | "gap") => true,
            Some("historyInvalidated") => event["conversationIDs"]
                .as_array()
                .is_none_or(|ids| ids.iter().any(conversation)),
            Some("conversationUpdated" | "conversationClassified") => {
                conversation(&event["conversation"]["id"])
            }
            Some("conversationRemoved" | "messageDeleted") => {
                conversation(&event["conversationID"])
            }
            Some("messageReceived") => {
                conversation(&event["message"]["conversationID"])
                    && if self.target.thread().is_some() {
                        thread(&event["message"]["threadID"])
                    } else {
                        includes_message(&event["message"]["id"])
                    }
            }
            Some("messageUpdated") => {
                conversation(&event["message"]["conversationID"])
                    && thread(&event["message"]["threadID"])
            }
            Some("historyLoaded") => {
                let history = &event["history"];
                if history["conversationID"].is_null() {
                    history["messages"].as_array().is_some_and(|messages| {
                        messages.iter().any(|message| {
                            conversation(&message["conversationID"]) && thread(&message["threadID"])
                        })
                    })
                } else {
                    conversation(&history["conversationID"])
                        && (history["threadID"].is_null() || thread(&history["threadID"]))
                }
            }
            Some("threadChanged") => {
                conversation(&event["conversationID"])
                    && page.events.iter().any(|fact| {
                        fact["type"] == "threadChanged"
                            && event["conversationID"]
                                .as_str()
                                .is_some_and(|id| matches_id(&fact["conversationID"], id))
                            && event["threadID"]
                                .as_str()
                                .is_some_and(|id| matches_id(&fact["threadID"], id))
                            && fact["change"]["type"] == event["change"]["type"]
                    })
            }
            Some("reactionChanged") => includes_message(&event["messageID"]),
            Some("readReceiptsChanged") => {
                conversation(&event["activity"]["conversationID"])
                    && page
                        .events
                        .iter()
                        .any(|fact| fact["type"] == "readReceiptsChanged")
            }
            _ => false,
        }
    }
}

pub(super) async fn refill(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    metadata_cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    conversation: &str,
) -> Result<(), OperationFailure> {
    let request = Request {
        header: Header {
            version: Version::CURRENT,
            request_id: format!("history-refill:{}", uuid::Uuid::new_v4()),
            account_id: Some(scope.provider.account.clone()),
            account_revision: None,
        },
        deadline: Some(now() + chrono::TimeDelta::seconds(30)),
        operation: "loadMessages".into(),
        payload: json!({"conversationID":conversation}),
    };
    let start = {
        let mut host = scope.host().map_err(|_| overloaded())?;
        HistoryRequest::admit_target(
            &mut host,
            ProviderHandle::new(scope.provider.account.clone(), scope.provider.ticket),
            &request,
            Target::decode(&request)?,
        )?
    };
    match start {
        RequestStart::LoadHistory(read) => {
            let result = read
                .run_load(scope, api, cookies, metadata_cookies, shutdown)
                .await;
            read.result.complete(result)
        }
        RequestStart::WaitQuery(mut wait) => wait.wait_result().await,
        _ => return Err(overloaded()),
    }
    .map(|_| ())
}

pub(super) fn identifier(value: &Value) -> Result<&str, OperationFailure> {
    value
        .as_str()
        .filter(|id| (1..=1024).contains(&id.len()))
        .ok_or_else(invalid_request)
}

fn matches_id(value: &Value, id: &str) -> bool {
    value.as_str().is_some_and(|value| equivalent(value, id))
}

pub(super) fn require_conversation(
    binding: &mut Binding,
    id: &str,
) -> Result<(), OperationFailure> {
    if binding
        .database
        .read(|storage| has_conversation(storage, id))
        .map_err(|_| provider_failure())?
    {
        Ok(())
    } else {
        Err(invalid_request())
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}

fn invalid_request() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}
