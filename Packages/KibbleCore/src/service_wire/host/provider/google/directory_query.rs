use super::{
    GoogleLiveSession, GoogleStartupError, ProviderDelivery, directory, startup::directory_details,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request, Version,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, RequestStart, Session,
            encode_reply, projection,
            provider::{
                commands::until_deadline,
                query::{PendingQuery, QueryCompletion},
            },
            provider_failure, refusal,
            runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{format, sync::Arc, vec::Vec};
use tokio::sync::watch;

pub struct DirectoryRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    result: QueryCompletion,
    _permit: Arc<()>,
}

impl DirectoryRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, now)?;
        Self::start(host, provider, request, now)
    }

    fn start(
        host: &mut ControlHost,
        provider: ProviderHandle,
        request: &Request,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, OperationFailure> {
        let maximum_age = maximum_age(&request.payload)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_ref().ok_or_else(overloaded)?;
        let channel = runtime
            .channel_changes()
            .borrow()
            .map(|link| link.channel)
            .ok_or_else(overloaded)?;
        if let Some(waiter) = runtime
            .directory_read
            .as_ref()
            .and_then(|query| query.join(channel, request))
        {
            return Ok(RequestStart::WaitQuery(waiter));
        }
        let fresh = runtime.directory_completed_at.is_some_and(|completed| {
            (now - completed)
                .to_std()
                .is_ok_and(|age| age.as_secs_f64() < maximum_age)
        });
        if fresh {
            let rows = binding
                .database
                .read(projection::conversations)
                .map_err(|_| provider_failure())?;
            return encode_reply(request.header.clone(), Ok(Value::Array(rows)))
                .map(RequestStart::Reply)
                .map_err(|_| provider_failure());
        }

        let permit = host.provider_work(&provider.account)?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let runtime = binding.runtime.as_mut().ok_or_else(overloaded)?;
        let (pending, result) = PendingQuery::start(channel);
        runtime.directory_read = Some(pending);
        Ok(RequestStart::LoadDirectory(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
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
        self.result.finish(self.header, Err(overloaded()))
    }

    pub(in crate::service_wire::host) async fn run(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Vec<u8>, EndpointError> {
        let result = self.load(scope, api, cookies, shutdown).await;
        self.result.finish(self.header, result)
    }

    async fn load(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Value, OperationFailure> {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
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
                value = self.refresh(scope, api, cookies, request_shutdown) => value,
            },
        }
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        if self.deadline.is_some_and(|deadline| deadline <= now()) {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel));
        if channel != Some(self.channel) {
            return Err(overloaded());
        }
        Ok(binding)
    }

    async fn refresh(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Value, OperationFailure> {
        let (before, changes) = {
            let mut host = scope.host().map_err(|_| overloaded())?;
            let binding = self.binding(&mut host)?;
            let changes = binding
                .runtime
                .as_ref()
                .ok_or_else(overloaded)?
                .directory_changes
                .subscribe();
            let before = binding
                .database
                .read(|storage| directory::table(projection::conversations(storage)?))
                .map_err(|_| provider_failure())?;
            (before, changes)
        };
        let snapshot = scope
            .read_directory(api, cookies, shutdown, now())
            .await
            .map_err(directory_failure)?;
        let mut host = scope.host().map_err(|_| overloaded())?;
        if changes.has_changed().unwrap_or(true) {
            return Err(overloaded());
        }
        let (current, events) = self
            .binding(&mut host)?
            .database
            .read(|storage| {
                let current = projection::conversations(storage)?;
                let indexed = directory::table(current.clone())?;
                let details = directory_details(snapshot.skipped);
                let statuses = projection::resource_statuses(storage)?;
                let mut events = resource_updates(&statuses, details);
                if let Some(rows) = snapshot.merge(storage, &indexed, &before)? {
                    events.insert(
                        0,
                        json!({"type":"conversationsChanged","conversations":rows}),
                    );
                }
                Ok((current, events))
            })
            .map_err(|_| provider_failure())?;
        let committed = if events.is_empty() {
            current
        } else {
            self.commit(&mut host, &events)?;
            self.binding(&mut host)?
                .database
                .read(projection::conversations)
                .map_err(|_| provider_failure())?
        };
        self.binding(&mut host)?
            .runtime
            .as_mut()
            .ok_or_else(overloaded)?
            .directory_completed_at = Some(now());
        Ok(Value::Array(committed))
    }

    fn commit(&self, host: &mut ControlHost, events: &[Value]) -> Result<(), OperationFailure> {
        let frames = events
            .iter()
            .map(serde_json::to_vec)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| provider_failure())?;
        let frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let id = format!("google-directory:{}", uuid::Uuid::new_v4());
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
        Ok(())
    }
}

pub(in crate::service_wire::host) async fn reconcile(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    mut cookies: impl CookieStore,
    mut changes: watch::Receiver<()>,
    mut connection: watch::Receiver<Option<super::device_activity::ActivityLink>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut pending = false;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => return,
            result = changes.changed() => {
                if result.is_err() { return; }
                pending = true;
            }
            result = connection.changed() => if result.is_err() { return; },
        }
        if !pending || connection.borrow_and_update().is_none() {
            continue;
        }
        pending = false;
        let at = now();
        let request = Request {
            header: Header {
                version: Version::CURRENT,
                request_id: format!("directory-repair:{}", uuid::Uuid::new_v4()),
                account_id: Some(scope.provider.account.clone()),
                account_revision: None,
            },
            deadline: Some(at + chrono::TimeDelta::seconds(30)),
            operation: "loadConversations".into(),
            payload: json!({}),
        };
        // A read already running when the invalidation happened may have begun
        // earlier. Wait for it to retire before starting the owned refresh.
        for _ in 0..2 {
            let start = (|| {
                let mut host = scope.host().map_err(|_| overloaded())?;
                DirectoryRequest::start(
                    &mut host,
                    ProviderHandle::new(scope.provider.account.clone(), scope.provider.ticket),
                    &request,
                    at,
                )
            })();
            match start {
                Ok(RequestStart::LoadDirectory(read)) => {
                    let result = read.load(scope, api, &mut cookies, shutdown.clone()).await;
                    let _ = read.result.complete(result);
                    break;
                }
                Ok(RequestStart::WaitQuery(mut wait)) => {
                    let _ = wait.wait_result().await;
                }
                _ => break,
            }
        }
    }
}

fn maximum_age(payload: &Value) -> Result<f64, OperationFailure> {
    let fields = payload.as_object().ok_or_else(invalid_request)?;
    let age = fields.get("maximumAge").filter(|age| !age.is_null());
    match age {
        None => Ok(0.0),
        Some(age) => age
            .as_f64()
            .filter(|age| (0.0..=300.0).contains(age))
            .ok_or_else(invalid_request),
    }
}

fn resource_updates(statuses: &[Value], details: Value) -> Vec<Value> {
    let prior = statuses
        .iter()
        .find(|status| status["resource"] == "directoryDetails");
    let next = &details["syncStatus"];
    let mut events = Vec::new();
    if prior != Some(next) && (prior.is_some() || next["phase"] != "ready") {
        events.push(details);
    }
    if statuses
        .iter()
        .any(|status| status["resource"] == "directory")
    {
        events.push(json!({"type":"resourceSyncChanged","syncStatus":{"resource":"directory","phase":"ready"}}));
    }
    events
}

fn directory_failure(error: GoogleStartupError) -> OperationFailure {
    let details = match error {
        GoogleStartupError::InvalidDirectory => json!({
            "type":"decoding","message":"Conversation summaries could not be read."
        }),
        GoogleStartupError::HttpStatus(401) => json!({"type":"notAuthenticated"}),
        _ => json!({"type":"transport","message":"Could not refresh conversations."}),
    };
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(details),
    }
}

fn invalid_request() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}
