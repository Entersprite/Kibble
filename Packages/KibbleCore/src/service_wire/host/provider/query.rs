use crate::storage::{Error, JournalPage, Storage};
use crate::{
    channel_host::Ticket,
    service::Failure,
    service_wire::{
        EventCursor, Header, OperationFailure, Request,
        host::{
            EndpointError, encode_reply, provider::commands::until_deadline, refusal, runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    sync::{Arc, Weak},
    vec::Vec,
};
use tokio::sync::watch;

pub(in crate::service_wire::host) fn unchanged_since(
    storage: &Storage<'_>,
    baseline: &EventCursor,
    mut affects: impl FnMut(&Value) -> bool,
) -> Result<bool, Error> {
    use crate::service_wire::host::journal;
    let end = journal::checkpoint(storage, &baseline.account_id)?;
    if end.stream_id != baseline.stream_id {
        return Ok(false);
    }
    let mut after = baseline.sequence;
    loop {
        let mut changed = false;
        let page = storage.read_journal(Some(after), end.sequence, 256, |_, body| {
            if !changed {
                let event: Value = serde_json::from_slice(body).map_err(|_| Error::Codec)?;
                changed = affects(&event);
            }
            Ok(())
        })?;
        if changed {
            return Ok(false);
        }
        match page {
            JournalPage::Replay {
                has_more: false, ..
            } => return Ok(true),
            JournalPage::Replay { delivered, .. } if delivered > after => after = delivered,
            _ => return Ok(false),
        }
    }
}

pub(in crate::service_wire::host) type QueryResult = Result<Value, OperationFailure>;
type Sender = watch::Sender<Option<QueryResult>>;

/// An in-flight query belongs to one provider channel. Joining keeps the
/// original provider deadline, while each waiter has its own response deadline.
pub(in crate::service_wire::host) struct PendingQuery {
    channel: Ticket,
    result: Weak<Sender>,
}

pub(in crate::service_wire::host) struct QueryCompletion(Arc<Sender>);

impl PendingQuery {
    pub fn start(channel: Ticket) -> (Self, QueryCompletion) {
        let result = Arc::new(watch::channel(None).0);
        (
            Self {
                channel,
                result: Arc::downgrade(&result),
            },
            QueryCompletion(result),
        )
    }

    pub fn is_active(&self) -> bool {
        self.result.strong_count() > 0
    }

    pub fn join(&self, channel: Ticket, request: &Request) -> Option<QueryWait> {
        if self.channel != channel {
            return None;
        }
        Some(QueryWait {
            header: request.header.clone(),
            deadline: request.deadline,
            result: self.result.upgrade()?.subscribe(),
        })
    }
}

impl QueryCompletion {
    pub fn finish(self, header: Header, result: QueryResult) -> Result<Vec<u8>, EndpointError> {
        encode_reply(header, self.complete(result))
    }

    pub fn complete(self, result: QueryResult) -> QueryResult {
        if self.0.receiver_count() > 0 {
            self.0.send_replace(Some(result.clone()));
        }
        result
    }
}

pub struct QueryWait {
    header: Header,
    deadline: Option<DateTime<Utc>>,
    result: watch::Receiver<Option<QueryResult>>,
}

impl QueryWait {
    pub(in crate::service_wire::host) async fn finish(mut self) -> Result<Vec<u8>, EndpointError> {
        let result = self.wait_result().await;
        encode_reply(self.header, result)
    }

    pub(in crate::service_wire::host) async fn wait_result(&mut self) -> QueryResult {
        tokio::select! {
            biased;
            _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
            value = self.result.wait_for(Option::is_some) => value.ok()
                .and_then(|value| value.as_ref().cloned()).unwrap_or_else(|| Err(refusal(Failure::Overloaded))),
        }
    }
}
