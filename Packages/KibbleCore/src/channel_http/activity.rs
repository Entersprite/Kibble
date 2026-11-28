use super::{CookieStore, Error, WebChannelHttp, absorb};
use crate::channel_host::{Channel, HttpRequest, Ticket};
use reqwest::Response;
use std::{boxed::Box, collections::BTreeSet, future, future::Future, pin::Pin, string::String};
use tokio::sync::watch;

/// The service owns the union of client interests. Only the provider can
/// turn one of these opaque conversation IDs into a WebChannel event.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct ActivityInterests {
    pub groups: BTreeSet<String>,
    pub active: Option<bool>,
    #[cfg(feature = "service-runtime")]
    pub presence: BTreeSet<String>,
    #[cfg(feature = "service-runtime")]
    pub discovered_presence: BTreeSet<String>,
}

#[cfg(feature = "service-runtime")]
impl ActivityInterests {
    pub fn presence_targets(&self) -> BTreeSet<String> {
        self.presence
            .union(&self.discovered_presence)
            .cloned()
            .collect()
    }
}

pub(crate) struct ActivitySource {
    pub updates: watch::Receiver<ActivityInterests>,
    pub pings: watch::Receiver<Option<ActivityPing>>,
    pub subscription: fn(&str) -> Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ActivityPing {
    pub channel: Ticket,
    pub round: u64,
    pub active: bool,
}

struct Pending {
    response: Pin<Box<dyn Future<Output = reqwest::Result<Response>> + Send>>,
    ping: Option<ActivityPing>,
}

#[derive(Default)]
pub(super) struct Forwarding {
    source: Option<ActivitySource>,
    pending: Option<Pending>,
    groups: BTreeSet<String>,
    channel: Option<Ticket>,
    ping: Option<ActivityPing>,
}

impl Forwarding {
    pub fn new(source: Option<ActivitySource>) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    pub fn reset(&mut self, channel: Option<Ticket>) {
        self.pending = None;
        self.groups.clear();
        self.channel = channel;
        self.ping = None;
    }

    fn retired(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.updates.has_changed().is_err())
    }

    pub async fn while_waiting<T>(
        &mut self,
        transport: &WebChannelHttp,
        channel: &mut Channel,
        cookies: &mut impl CookieStore,
        wait: impl Future<Output = T>,
    ) -> Result<Option<T>, Error> {
        let mut wait = core::pin::pin!(wait);
        loop {
            if self.retired() {
                return Ok(None);
            }
            self.prepare(transport, channel, cookies)?;
            tokio::select! {
                result = &mut wait => return Ok(Some(result)),
                reply = response(&mut self.pending) => {
                    self.pending = None;
                    if let Ok(head) = reply {
                        absorb(cookies, &head)?;
                    }
                }
                confirmed = changed(&mut self.source) => {
                    if !confirmed {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn prepare(
        &mut self,
        transport: &WebChannelHttp,
        channel: &mut Channel,
        cookies: &mut impl CookieStore,
    ) -> Result<(), Error> {
        if let Some(ping) = self.pending.as_ref().and_then(|pending| pending.ping) {
            if self
                .source
                .as_ref()
                .filter(|source| source.pings.borrow().is_some())
                .and_then(|source| source.updates.borrow().active)
                != Some(ping.active)
            {
                self.pending = None;
            }
        }
        if self.pending.is_none() {
            if let Some((request, ping)) = self.next(channel) {
                self.pending = Some(Pending {
                    response: Box::pin(transport.prepare(request, cookies)?.send()),
                    ping,
                });
            }
        }
        Ok(())
    }

    fn next(&mut self, channel: &mut Channel) -> Option<(HttpRequest, Option<ActivityPing>)> {
        let source = self.source.as_mut()?;
        let desired = source.updates.borrow_and_update();
        self.groups.retain(|group| desired.groups.contains(group));
        let ping = *source.pings.borrow_and_update();
        if let Some(ping) = ping.filter(|ping| {
            Some(ping.channel) == self.channel
                && Some(*ping) != self.ping
                && Some(ping.active) == desired.active
        }) {
            let (_, request) = channel.activity(ping.active)?;
            self.ping = Some(ping);
            return Some((request, Some(ping)));
        }
        for group in desired.groups.difference(&self.groups) {
            if let Some(event) = (source.subscription)(group) {
                let request = channel.subscribe(&event)?.1;
                self.groups.insert(group.clone());
                return Some((request, None));
            }
        }
        None
    }
}

async fn changed(source: &mut Option<ActivitySource>) -> bool {
    match source {
        Some(source) => {
            tokio::select! {
                result = source.updates.changed() => result.is_ok(),
                result = source.pings.changed() => result.is_ok(),
            }
        }
        None => future::pending().await,
    }
}

async fn response(pending: &mut Option<Pending>) -> reqwest::Result<Response> {
    match pending {
        Some(pending) => pending.response.as_mut().await,
        None => future::pending().await,
    }
}
