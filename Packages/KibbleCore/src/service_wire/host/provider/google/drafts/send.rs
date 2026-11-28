use super::super::unsent::wire::{Collection, Scope, wire_id};
use super::{
    Address, Requests, invalid, matches_snapshot, overloaded, parse_address, same_record,
    valid_snapshot,
};
use crate::{
    channel_host::Ticket,
    channel_http::CookieStore,
    service::Failure,
    service_wire::{
        EventCursor, OperationFailure,
        host::{Binding, CommandOutcome, ControlHost, provider::commands::until_deadline, refusal},
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::DynamicMessage;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

pub struct SendDraft {
    snapshot: Value,
    address: Address,
    channel: Ticket,
    lane: Arc<Mutex<()>>,
}

pub(in crate::service_wire::host::provider::google) struct PreparedDraft<'a> {
    scope: Scope<'a>,
    address: &'a Address,
    proof: Option<EventCursor>,
    record: &'a str,
    _lane: MutexGuard<'a, ()>,
}

impl SendDraft {
    pub(in crate::service_wire::host) fn admit(
        snapshot: &Value,
        command: &Value,
        binding: &mut Binding,
    ) -> Result<Self, OperationFailure> {
        let address = parse_address(&snapshot["id"]["address"])?;
        if command["type"] != "sendMessage"
            || !address.matches(&json!({
                "conversation":command["conversationID"],
                "thread":command["threadID"]
            }))
            || command["localID"].as_str().is_none_or(str::is_empty)
            || command["text"].as_str().is_none_or(str::is_empty)
            || !command["content"]["forwardSource"].is_null()
            || snapshot["canRestore"] != true
            || !valid_snapshot(snapshot, &address)
        {
            return Err(invalid());
        }
        let status = binding
            .runtime
            .as_mut()
            .ok_or_else(|| refusal(Failure::UnsupportedOperation))?;
        let channel = status
            .channel_changes()
            .borrow()
            .map(|link| link.channel)
            .ok_or_else(overloaded)?;
        let lane = status
            .mutation_lanes
            .lane(&address.conversation, address.thread.as_deref());
        Ok(Self {
            snapshot: snapshot.clone(),
            address,
            channel,
            lane,
        })
    }

    pub(in crate::service_wire::host::provider::google) async fn prepare<'a, C: CookieStore>(
        &'a self,
        session: &mut Requests<'_, 'a, C>,
        deadline: Option<DateTime<Utc>>,
        clock: &mut impl FnMut() -> DateTime<Utc>,
    ) -> Result<PreparedDraft<'a>, CommandOutcome> {
        let mut shutdown = session.shutdown.clone();
        let lane = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => return Err(CommandOutcome::NotSubmitted),
            _ = until_deadline(deadline, clock()) => return Err(CommandOutcome::NotSubmitted),
            lane = self.lane.lock() => lane,
        };
        let scope = Scope {
            provider: session.scope.provider,
            channel: self.channel,
            collection: Collection::Drafts(Some(&self.address)),
        };
        let proof = match scope.probe_draft(session, deadline, clock()).await {
            Ok((current, fence)) => current
                .as_ref()
                .filter(|current| current["canRestore"] == true)
                .filter(|current| matches_snapshot(Some(&self.snapshot), Some(current)))
                .map(|_| fence),
            Err(error)
                if error
                    .details
                    .as_ref()
                    .is_some_and(|error| error["type"] == "notAuthenticated") =>
            {
                return Err(CommandOutcome::AuthenticationLost);
            }
            Err(_) => None,
        };
        let record = self.snapshot["id"]["record"]
            .as_str()
            .ok_or(CommandOutcome::NotSubmitted)?;
        Ok(PreparedDraft {
            scope,
            address: &self.address,
            proof,
            record,
            _lane: lane,
        })
    }
}

impl PreparedDraft<'_> {
    pub(in crate::service_wire::host::provider::google) fn identity(
        &self,
        host: &mut ControlHost,
    ) -> Option<DynamicMessage> {
        let fence = self.proof.as_ref()?;
        if !self.scope.current(host, fence).ok()? {
            return None;
        }
        wire_id(self.address, self.record)
    }

    pub(in crate::service_wire::host::provider::google) async fn consumed<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        deadline: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> bool {
        self.scope
            .probe_draft(session, deadline, now)
            .await
            .is_ok_and(|(row, _)| {
                row.as_ref()
                    .is_none_or(|row| !same_record(row, self.record))
            })
    }
}

impl Scope<'_> {
    pub(in crate::service_wire::host::provider::google) async fn probe_draft<C: CookieStore>(
        &self,
        session: &mut Requests<'_, '_, C>,
        deadline: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<(Option<Value>, EventCursor), OperationFailure> {
        let mut connection = self.connection(session.scope)?;
        let mut shutdown = session.shutdown.clone();
        let (page, fence) = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => Err(overloaded()),
            _ = connection.wait_for(|link| link.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
            _ = until_deadline(deadline, now) => Err(refusal(Failure::DeadlineExceeded)),
            read = self.read_drafts(session, None) => read,
        }?;
        Ok((page.single()?, fence))
    }
}
