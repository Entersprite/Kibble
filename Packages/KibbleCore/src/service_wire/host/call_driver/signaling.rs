//! Trusted, lease-scoped provider effects for the platform call driver.

use super::{Device, Key};
use crate::{
    channel_http::{
        CookieStore, GoogleRpc, RpcError,
        meet::{Configuration, DeviceRpc, MeetingLinks, device},
    },
    service::Failure,
    service_wire::host::{BinaryReply, ControlHost, EndpointError, ProviderHandle},
    storage::Error,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct SignalRequest {
    device: Device,
    ticket: Uuid,
    request: DeviceRpc,
}

pub(super) struct SignalSession {
    config: Arc<Configuration>,
    stopping: watch::Sender<bool>,
    active: Vec<Weak<()>>,
    space: String,
    pub(super) url: String,
    initial: Option<Invite>,
    guest: Option<(Uuid, String)>,
    receipts: BTreeSet<String>,
    lifecycle: device::Lifecycle,
}

enum Invite {
    Waiting(String),
    Ready(String),
    Sent,
}

impl SignalSession {
    pub(super) fn new(
        config: Configuration,
        space: String,
        url: String,
        invite: Option<String>,
        receiver: Option<device::Receiver>,
    ) -> Self {
        Self {
            config: Arc::new(config),
            stopping: watch::Sender::new(false),
            active: Vec::new(),
            lifecycle: device::Lifecycle::new(space.clone(), receiver),
            space,
            url,
            initial: invite.map(Invite::Waiting),
            guest: None,
            receipts: BTreeSet::new(),
        }
    }

    pub(super) fn audio_ready(&mut self) -> Result<(), Error> {
        if let Some(Invite::Waiting(peer)) = self
            .initial
            .take_if(|invite| matches!(invite, Invite::Waiting(..)))
        {
            self.initial = Some(Invite::Ready(peer));
            Ok(())
        } else {
            Err(Error::StaleAccount)
        }
    }

    pub(super) fn stop(&self) {
        self.stopping.send_replace(true);
    }

    pub(super) fn grant_guest(&mut self, command: Uuid, peer: String) {
        self.guest = Some((command, peer));
    }

    pub(super) fn clear_guest(&mut self, command: Uuid) {
        if self
            .guest
            .as_ref()
            .is_some_and(|(pending, _)| *pending == command)
        {
            self.guest = None;
        }
    }

    fn reserve(&mut self) -> Result<Arc<()>, EndpointError> {
        self.active.retain(|permit| permit.strong_count() != 0);
        if self.active.len() >= 8 {
            return Err(EndpointError::Refused(Failure::Overloaded));
        }
        let permit = Arc::new(());
        self.active.push(Arc::downgrade(&permit));
        Ok(permit)
    }
}

pub(in crate::service_wire::host) struct SignalDispatch {
    account: String,
    provider: u64,
    key: Key,
    ticket: Uuid,
    stopping: watch::Receiver<bool>,
    config: Arc<Configuration>,
    request: DeviceRpc,
    body: Vec<u8>,
    teardown: bool,
    _permit: Arc<()>,
}

impl ControlHost {
    pub(in crate::service_wire::host) fn admit_signal(
        &mut self,
        input: SignalRequest,
        body: Vec<u8>,
    ) -> Result<SignalDispatch, EndpointError> {
        input.request.validate_intent(&body).map_err(rpc_failure)?;
        let key = input.device.key();
        let lease = self
            .calls
            .ports
            .get_mut(&key)
            .and_then(|port| port.lease.as_mut())
            .filter(|lease| lease.ticket == input.ticket)
            .ok_or(EndpointError::Refused(Failure::NotAuthorized))?;
        let signaling = lease
            .signaling
            .as_mut()
            .ok_or(EndpointError::Refused(Failure::AccountDisabled))?;
        let cancel_id = input
            .request
            .is_cancel_invite()
            .then(|| {
                signaling
                    .receipts
                    .iter()
                    .find(|id| DeviceRpc::cancels_invite(&body, id))
                    .cloned()
            })
            .flatten();
        let teardown = cancel_id.is_some()
            || input
                .request
                .transition
                .as_ref()
                .is_some_and(device::Intent::is_leave);
        if lease.stopping && !teardown {
            return Err(EndpointError::Refused(Failure::AccountDisabled));
        }
        let denied = EndpointError::Refused(Failure::NotAuthorized);
        let inviting = input.request.is_invite();
        let initial = inviting
            && matches!(&signaling.initial,
            Some(Invite::Ready(peer)) if DeviceRpc::invites(&body, &signaling.space, peer, None));
        let guest = inviting
            && signaling.guest.as_ref().is_some_and(|(command, peer)| {
                DeviceRpc::invites(&body, &signaling.space, peer, Some(*command))
            });
        if (input.request.is_cancel_invite() && cancel_id.is_none())
            || (inviting && !initial && !guest)
        {
            return Err(denied);
        }
        let permit = signaling.reserve()?;
        if initial {
            signaling.initial = Some(Invite::Sent);
        } else if guest {
            signaling.guest = None;
        } else if let Some(id) = cancel_id {
            signaling.receipts.remove(&id);
        }
        Ok(SignalDispatch {
            account: lease.provider.account.clone(),
            provider: lease.provider.ticket,
            key,
            ticket: input.ticket,
            stopping: signaling.stopping.subscribe(),
            config: signaling.config.clone(),
            request: input.request,
            body,
            teardown,
            _permit: permit,
        })
    }
}

impl SignalDispatch {
    pub(in crate::service_wire::host) fn account(&self) -> &str {
        &self.account
    }

    pub(in crate::service_wire::host) async fn run<C: CookieStore>(
        mut self,
        host: &core::cell::RefCell<ControlHost>,
        provider: &ProviderHandle,
        api: &GoogleRpc,
        cookies: &mut C,
        shutdown: watch::Receiver<bool>,
    ) -> Result<BinaryReply, EndpointError> {
        let retired = EndpointError::Refused(Failure::AccountDisabled);
        if provider.account != self.account
            || provider.ticket != self.provider
            || self.stopping.has_changed().is_err()
            || (*self.stopping.borrow() && !self.teardown)
        {
            return Err(retired);
        }
        let inviting = self.request.is_invite();
        let method = String::from(self.request.method());
        let observation = if matches!(method.as_str(), device::UPDATE | device::COLLECTIONS)
            && self.request.transition.is_none()
        {
            self.body.clone()
        } else {
            Vec::new()
        };
        let (dispatch, payload) = {
            let mut host = host.borrow_mut();
            let signaling = self.signal_session(&mut host)?;
            if let Some(intent) = &self.request.transition {
                let (dispatch, payload) = signaling
                    .lifecycle
                    .prepare(intent, self.request.token())
                    .ok_or(EndpointError::Refused(Failure::NotAuthorized))?;
                (Some(dispatch), payload)
            } else {
                if !signaling.lifecycle.allowed_raw(&method, &self.body) {
                    return Err(EndpointError::Refused(Failure::NotAuthorized));
                }
                (None, core::mem::take(&mut self.body))
            }
        };
        let result = MeetingLinks {
            api,
            cookies,
            shutdown,
        }
        .device_rpc(&self.config, &self.request, payload)
        .await;
        {
            let mut host = host.borrow_mut();
            let signaling = self.signal_session(&mut host)?;
            if let Some(dispatch) = dispatch {
                if let Ok((reply, body)) = &result {
                    signaling
                        .lifecycle
                        .complete(dispatch, reply, body)
                        .map_err(rpc_failure)?;
                } else {
                    signaling.lifecycle.abandoned(&dispatch);
                }
            } else if let Ok((reply, body)) = &result {
                signaling
                    .lifecycle
                    .observe(&method, &observation, reply, body);
                if inviting && reply.status == 200 {
                    if let Some(id) = DeviceRpc::accepted_invite(body) {
                        signaling.receipts.insert(id);
                    }
                }
            }
        }
        let (reply, body) = result.map_err(rpc_failure)?;
        let header = serde_json::to_vec(&reply).map_err(|_| EndpointError::Storage)?;
        Ok(BinaryReply { header, body })
    }

    fn signal_session<'a>(
        &self,
        host: &'a mut ControlHost,
    ) -> Result<&'a mut SignalSession, EndpointError> {
        host.calls
            .ports
            .get_mut(&self.key)
            .and_then(|port| port.lease.as_mut())
            .filter(|lease| lease.ticket == self.ticket)
            .and_then(|lease| lease.signaling.as_mut())
            .ok_or(EndpointError::Refused(Failure::AccountDisabled))
    }
}

fn rpc_failure(error: RpcError) -> EndpointError {
    match error {
        RpcError::CancelledBeforeSend | RpcError::Cancelled => {
            EndpointError::Refused(Failure::AccountDisabled)
        }
        RpcError::RequestCredentials => EndpointError::Refused(Failure::AuthenticationRequired),
        RpcError::ResponseTooLarge => EndpointError::FrameTooLarge,
        RpcError::InvalidRequest => EndpointError::Refused(Failure::UnsupportedOperation),
        _ => EndpointError::Storage,
    }
}
