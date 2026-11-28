use super::{
    ChannelDelivery, ControlHost, GoogleMessageRead, GoogleMessageReadback, GoogleReadError,
    ProviderHandle, ProviderIngressError, cursor::RecoveredRevisions,
};
use crate::{
    channel_http::{
        self, ChannelSignals, CookieStore, Exit, GoogleRpc, Receive, Signals, WebChannelHttp,
    },
    provider_batch,
    storage::Error,
};
use chrono::{DateTime, Utc};
use core::{
    cell::{RefCell, RefMut},
    sync::atomic::{AtomicBool, Ordering},
};
use std::{format, time::Duration, vec::Vec};
use tokio::{sync::watch, time};

const REACTION_SETTLE: Duration = Duration::from_secs(1);
pub(super) const READBACK_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleLiveError {
    AlreadyRunning,
    HostBusy,
    Http(channel_http::Error),
    Ingress(ProviderIngressError),
    Readback(GoogleReadError),
    MissingReadback,
    ReadbackDeadline,
}

impl From<ProviderIngressError> for GoogleLiveError {
    fn from(error: ProviderIngressError) -> Self {
        Self::Ingress(error)
    }
}

impl From<channel_http::Error> for GoogleLiveError {
    fn from(error: channel_http::Error) -> Self {
        Self::Http(error)
    }
}

/// Drives one authorized Google provider generation on its account
/// executor. All SQLite borrows are synchronous and end before any await.
pub struct GoogleLiveSession<'a> {
    pub host: &'a RefCell<ControlHost>,
    pub provider: &'a ProviderHandle,
    pub api_key: &'a str,
    pub xsrf_token: Option<&'a str>,
}

impl GoogleLiveSession<'_> {
    /// The account owner supplies the transport, custody and shutdown
    /// signal. It also owns retirement of the provider handle.
    pub async fn run<C: CookieStore>(
        &self,
        transport: &WebChannelHttp,
        cookies: &mut C,
        signals: Signals,
        clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Exit, GoogleLiveError> {
        if *signals.shutdown.borrow() || signals.shutdown.has_changed().is_err() {
            return Ok(Exit::Cancelled);
        }
        let _claim = LiveClaim::acquire(&self.provider.live)?;
        let api = transport.rpc(self.api_key.into());
        self.run_claimed(
            transport,
            &api,
            cookies,
            signals.into(),
            clock,
            async |_, _, _, _| Ok(RecoveredRevisions::default()),
        )
        .await
    }

    pub(super) async fn run_claimed<
        C: CookieStore,
        E: From<GoogleLiveError> + From<channel_http::Error>,
    >(
        &self,
        transport: &WebChannelHttp,
        api: &GoogleRpc,
        cookies: &mut C,
        signals: ChannelSignals,
        mut clock: impl FnMut() -> DateTime<Utc>,
        mut prepare: impl for<'a> AsyncFnMut(
            &'a GoogleRpc,
            &'a mut C,
            watch::Receiver<bool>,
            &'a mut dyn FnMut() -> DateTime<Utc>,
        ) -> Result<RecoveredRevisions, E>,
    ) -> Result<Exit, E> {
        self.authorize()?;
        let shutdown = signals.shutdown.clone();
        let session = uuid::Uuid::new_v4();
        let mut prefix = 0u64;
        let mut recovered = RecoveredRevisions::default();
        transport
            .run_staged(cookies, signals, async |receive, cookies| {
                match receive {
                    Receive::Starting => {
                        #[cfg(feature = "service-runtime")]
                        self.host()?
                            .suspend_activity(self.provider)
                            .map_err(GoogleLiveError::from)?;
                    }
                    Receive::Opened(channel) => {
                        recovered = prepare(api, cookies, shutdown.clone(), &mut clock).await?;
                        #[cfg(not(feature = "service-runtime"))]
                        let _ = channel;
                        #[cfg(feature = "service-runtime")]
                        self.publish_connection(
                            crate::service_wire::host::runtime::Connection::Connected,
                            Some(super::device_activity::ActivityLink { channel }),
                            clock(),
                        )?;
                    }
                    #[cfg(feature = "service-runtime")]
                    Receive::Reconnecting(attempt) => {
                        self.publish_connection(
                            crate::service_wire::host::runtime::Connection::Reconnecting(attempt),
                            None,
                            clock(),
                        )?;
                    }
                    Receive::Arrays(arrays) => {
                        let received = clock();
                        prefix = prefix
                            .checked_add(1)
                            .ok_or(GoogleLiveError::Ingress(Error::Overloaded.into()))?;
                        let id = format!("google-channel:{session}:{prefix}");
                        let delivery = self
                            .host()?
                            .decode_google_channel(self.provider, &id, arrays, received, &recovered)
                            .map_err(GoogleLiveError::from)?;
                        self.deliver(&id, delivery, received, api, cookies, shutdown.clone())
                            .await?;
                    }
                }
                Ok(true)
            })
            .await
    }

    #[cfg(feature = "service-runtime")]
    fn publish_connection(
        &self,
        connection: crate::service_wire::host::runtime::Connection,
        activity: Option<super::device_activity::ActivityLink>,
        now: DateTime<Utc>,
    ) -> Result<(), GoogleLiveError> {
        self.host()?
            .runtime_connection(self.provider, connection, activity, now)?;
        Ok(())
    }

    async fn deliver(
        &self,
        id: &str,
        delivery: ChannelDelivery,
        received: DateTime<Utc>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GoogleLiveError> {
        let readbacks = if delivery.reads().next().is_none() {
            Vec::new()
        } else {
            time::timeout(READBACK_DEADLINE, async {
                if delivery.reads().any(GoogleMessageRead::is_reaction) {
                    time::sleep(REACTION_SETTLE).await;
                }
                self.resolve(&delivery, api, cookies, shutdown, false).await
            })
            .await
            .map_err(|_| GoogleLiveError::ReadbackDeadline)??
        };
        self.host()?
            .commit_google_delivery(self.provider, id, delivery, readbacks, received)?;
        Ok(())
    }

    pub(super) async fn resolve(
        &self,
        delivery: &ChannelDelivery,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        recovering: bool,
    ) -> Result<Vec<GoogleMessageReadback>, GoogleLiveError> {
        let mut completed: Vec<GoogleMessageReadback> = Vec::new();
        let mut total = 0usize;
        for read in delivery.reads() {
            let proof = match completed.iter().find_map(|proof| proof.for_repeat(read)) {
                Some(proof) => proof,
                None => {
                    self.authorize()?;
                    read.fetch(api, self.xsrf_token, cookies, shutdown.clone())
                        .await
                        .map_err(GoogleLiveError::Readback)?
                        .or_else(|| recovering.then(|| read.missing_reaction()).flatten())
                        .ok_or(GoogleLiveError::MissingReadback)?
                }
            };
            let length = serde_json::to_vec(proof.event())
                .map_err(|_| ProviderIngressError::Storage(Error::Codec))?
                .len();
            total = total.saturating_add(length);
            if !provider_batch::fits_projection(total) {
                return Err(ProviderIngressError::Storage(Error::FrameTooLarge).into());
            }
            completed.push(proof);
        }
        Ok(completed)
    }

    pub(super) fn authorize(&self) -> Result<(), GoogleLiveError> {
        self.host()?.provider_binding(self.provider)?;
        Ok(())
    }

    pub(super) fn host(&self) -> Result<RefMut<'_, ControlHost>, GoogleLiveError> {
        self.host
            .try_borrow_mut()
            .map_err(|_| GoogleLiveError::HostBusy)
    }
}

pub(super) struct LiveClaim<'a>(&'a AtomicBool);

impl<'a> LiveClaim<'a> {
    pub(super) fn acquire(state: &'a AtomicBool) -> Result<Self, GoogleLiveError> {
        if state.swap(true, Ordering::Acquire) {
            return Err(GoogleLiveError::AlreadyRunning);
        }
        Ok(Self(state))
    }
}

impl Drop for LiveClaim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
