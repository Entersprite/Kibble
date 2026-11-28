//! A provider-generation listener and its ephemeral, account-scoped offers.

use super::{Recipient, Sources, View};
use crate::{
    channel_http::{
        CookieStore, GoogleRpc, RpcError,
        meet::valid_reference,
        meet_push::{self, Event, Ring},
    },
    service_wire::host::GoogleLiveSession,
};
use std::{collections::VecDeque, string::String, sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{self, Instant},
};
use uuid::Uuid;

const EXPIRES_AFTER: Duration = Duration::from_secs(36);
const MAXIMUM_RETIRED: usize = 256;

#[derive(Clone, PartialEq)]
pub(in crate::service_wire::host) struct Notice {
    pub id: Uuid,
    pub recipient: Recipient,
}

pub(super) struct Offer {
    notice: Notice,
    ring: Arc<Ring>,
    expires: Instant,
    valid: watch::Sender<bool>,
    claimed: bool,
}

pub(in crate::service_wire::host) struct Acceptance {
    pub notice: Notice,
    pub ring: Arc<Ring>,
    pub valid: watch::Receiver<bool>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Status {
    #[default]
    Idle,
    Starting,
    Ready,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Mode {
    #[default]
    Unobserved,
    Enabled,
    Paused,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Demand {
    mode: Mode,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Listener {
    demand: watch::Sender<Demand>,
    status: Status,
    offer: Option<Offer>,
    retired: VecDeque<String>,
}

impl Listener {
    pub(super) fn update_view(&self, source: &watch::Sender<View>) {
        let notice = self
            .offer
            .as_ref()
            .filter(|offer| !offer.claimed)
            .map(|offer| &offer.notice);
        source.send_if_modified(|view| {
            let listening = self.status == Status::Ready;
            let starting = self.status == Status::Starting;
            if view.incoming.as_ref() == notice
                && view.listening == listening
                && view.listener_starting == starting
            {
                return false;
            }
            view.incoming = notice.cloned();
            view.listening = listening;
            view.listener_starting = starting;
            view.sequence = view.sequence.saturating_add(1);
            true
        });
    }

    fn retire(&mut self, id: &str) {
        if self.retired.iter().any(|old| old == id) {
            return;
        }
        if self.retired.len() == MAXIMUM_RETIRED {
            self.retired.pop_front();
        }
        self.retired.push_back(id.into());
    }

    fn clear(&mut self) {
        if let Some(offer) = self.offer.take() {
            offer.valid.send_replace(false);
            self.retire(&offer.ring.id);
        }
    }

    fn offer(&mut self, ring: Ring, recipients: &[Recipient]) {
        if self.retired.iter().any(|id| id == &ring.id)
            || self
                .offer
                .as_ref()
                .is_some_and(|offer| offer.ring.id == ring.id)
        {
            return;
        }
        let dm = ring.dm.strip_prefix("dm/").unwrap_or(&ring.dm);
        let recipient = (self.status == Status::Ready
            && self.offer.is_none()
            && valid_reference(&ring.reference))
        .then(|| {
            recipients
                .iter()
                .find(|recipient| recipient.conversation_id.strip_prefix("dm/") == Some(dm))
        })
        .flatten();
        if let Some(recipient) = recipient {
            self.offer = Some(Offer {
                notice: Notice {
                    id: Uuid::new_v4(),
                    recipient: recipient.clone(),
                },
                ring: Arc::new(ring),
                expires: Instant::now() + EXPIRES_AFTER,
                valid: watch::Sender::new(true),
                claimed: false,
            });
        } else {
            self.retire(&ring.id);
        }
    }

    fn event(&mut self, event: Event, recipients: &[Recipient]) {
        match event {
            Event::Started => self.status = Status::Ready,
            Event::Ring(ring) => self.offer(ring, recipients),
            Event::Ended(id) => {
                if self.offer.as_ref().is_some_and(|offer| offer.ring.id == id) {
                    self.clear();
                } else {
                    self.retire(&id);
                }
            }
        }
    }
}

impl Sources {
    pub(super) fn observe_listener(&self) {
        self.incoming.demand.send_if_modified(|demand| {
            if demand.mode != Mode::Unobserved {
                return false;
            }
            demand.mode = Mode::Enabled;
            true
        });
    }

    pub(super) fn set_listener(&mut self, enabled: bool) {
        self.incoming.demand.send_modify(|demand| {
            demand.mode = if enabled { Mode::Enabled } else { Mode::Paused };
            demand.revision = demand.revision.wrapping_add(1);
        });
        self.incoming.status = if enabled {
            Status::Starting
        } else {
            Status::Idle
        };
        self.incoming.clear();
        self.update_incoming();
    }

    pub(super) fn claim_incoming(&mut self, id: Uuid, accept: bool) -> Option<Acceptance> {
        let offer = self.incoming.offer.as_mut().filter(|offer| {
            offer.notice.id == id && !offer.claimed && Instant::now() < offer.expires
        })?;
        offer.claimed = accept;
        let claim = Acceptance {
            notice: offer.notice.clone(),
            ring: offer.ring.clone(),
            valid: offer.valid.subscribe(),
        };
        if !accept {
            self.incoming.clear();
        }
        self.update_incoming();
        Some(claim)
    }

    pub(super) fn check_incoming_recipient(&mut self) {
        if let Some(offer) = &mut self.incoming.offer {
            let recipient = self.directory.as_ref().and_then(|(_, recipients)| {
                recipients.iter().find(|recipient| {
                    recipient.conversation_id == offer.notice.recipient.conversation_id
                        && recipient.member_id == offer.notice.recipient.member_id
                })
            });
            if let Some(recipient) = recipient {
                offer.notice.recipient = recipient.clone();
            } else {
                self.incoming.clear();
            }
            self.update_incoming();
        }
    }

    fn update_incoming(&self) {
        for source in self.devices.values() {
            self.incoming.update_view(&source.view);
        }
    }
}

pub(in crate::service_wire::host) fn finish(
    scope: &GoogleLiveSession<'_>,
    id: Uuid,
) -> Result<(), RpcError> {
    with_sources(scope, |sources| {
        if !sources.incoming.offer.as_ref().is_some_and(|offer| {
            offer.notice.id == id && offer.claimed && offer.expires > Instant::now()
        }) {
            return Err(RpcError::Cancelled);
        }
        sources.incoming.clear();
        sources.update_incoming();
        Ok(())
    })?
}

pub(in crate::service_wire::host) async fn run<C: CookieStore>(
    scope: &GoogleLiveSession<'_>,
    api: &GoogleRpc,
    mut cookies: C,
    mut shutdown: watch::Receiver<bool>,
) {
    let Some(endpoint) = meet_push::endpoint(api) else {
        return;
    };
    let Ok(mut demand) = with_sources(scope, |sources| sources.incoming.demand.subscribe()) else {
        return;
    };
    let _ = async {
        loop {
            let current = tokio::select! {
                biased;
                _ = shutdown.wait_for(|closed| *closed) => return Ok::<(), RpcError>(()),
                result = demand.wait_for(|demand| demand.mode == Mode::Enabled) => *result.map_err(|_| RpcError::Cancelled)?,
            };
            set_status(scope, Status::Starting)?;
            let mut watch = meet_push::Watch { api, cookies: &mut cookies, endpoint: endpoint.clone() };
            let receiving = watch.run(|event| {
                with_sources(scope, |sources| {
                    if *sources.incoming.demand.borrow() != current {
                        return Err(RpcError::Cancelled);
                    }
                    let recipients = sources.directory.as_ref().map_or(&[][..], |(_, rows)| rows.as_slice());
                    sources.incoming.event(event, recipients);
                    sources.update_incoming();
                    Ok(())
                })?
            });
            let mut receiving = core::pin::pin!(receiving);
            let mut expiry = time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|closed| *closed) => return Ok(()),
                    _ = demand.wait_for(|demand| *demand != current) => break,
                    _ = &mut receiving => break,
                    _ = expiry.tick() => with_sources(scope, |sources| {
                        if sources.incoming.offer.as_ref().is_some_and(|offer| Instant::now() >= offer.expires) {
                            sources.incoming.clear();
                            sources.update_incoming();
                        }
                    })?,
                }
            }
            if *demand.borrow() != current {
                continue;
            }
            set_status(scope, Status::Idle)?;
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|closed| *closed) => return Ok(()),
                _ = demand.wait_for(|demand| *demand != current) => {}
                _ = time::sleep(Duration::from_secs(5)) => {}
            }
        }
    }.await;
    let _ = set_status(scope, Status::Idle);
}

fn set_status(scope: &GoogleLiveSession<'_>, status: Status) -> Result<(), RpcError> {
    with_sources(scope, |sources| {
        sources.incoming.status = status;
        if status == Status::Idle {
            sources.incoming.clear();
        }
        sources.update_incoming();
    })
}

fn with_sources<T>(
    scope: &GoogleLiveSession<'_>,
    apply: impl FnOnce(&mut Sources) -> T,
) -> Result<T, RpcError> {
    let mut host = scope
        .host
        .try_borrow_mut()
        .map_err(|_| RpcError::Cancelled)?;
    let (_, binding) = host
        .provider_binding(scope.provider)
        .map_err(|_| RpcError::Cancelled)?;
    let runtime = binding.runtime.as_mut().ok_or(RpcError::Cancelled)?;
    Ok(apply(&mut runtime.call_sources))
}
