use super::{
    GoogleLiveSession, ProviderDelivery,
    own_status::{OwnState, OwnStatus, Part},
    proto,
    recovery::build_header,
};
use crate::{
    channel_host::Ticket,
    channel_http::{ActivityInterests, ActivityPing, CookieStore, GoogleRpc, RpcRequest},
    service_wire::host::records::equivalent,
};
use chrono::{DateTime, Utc};
use prost_reflect::{Value as Wire, prost::Message};
use std::{
    format, future,
    time::{Duration, SystemTime},
    vec::Vec,
};
use tokio::{
    sync::watch,
    time::{self, Instant},
};

pub(in crate::service_wire::host) const INTERVAL: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub(in crate::service_wire::host) struct ActivityLink {
    pub channel: Ticket,
}

pub(in crate::service_wire::host) struct DeviceActivity {
    pub connection: watch::Receiver<Option<ActivityLink>>,
    pub desired: watch::Receiver<ActivityInterests>,
    pub pings: watch::Sender<Option<ActivityPing>>,
    pub own_state: OwnState,
    pub interval: Duration,
}

impl DeviceActivity {
    pub async fn run(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut connection = self.connection.clone();
        let mut reporter = Reporter {
            scope,
            api,
            cookies,
            shutdown,
            own: self.own_state.clone(),
        };
        loop {
            let link = match connection.wait_for(Option::is_some).await {
                Ok(link) => link.expect("ready activity link"),
                Err(_) => return,
            };
            // The observed link was copied, so the watcher can be updated
            // while an RPC is held. Rebinding drops the whole active round.
            let mut current = connection.clone();
            let mut desired = self.desired.clone();
            tokio::select! {
                biased;
                changed = current.wait_for(|next| next.is_none_or(|next| next.channel != link.channel)) => {
                    self.pings.send_replace(None);
                    if changed.is_err() {
                        return;
                    }
                }
                _ = reporter.online(link.channel, &mut desired, &self.pings, self.interval) => return,
            }
        }
    }
}

struct Reporter<'a, 'host, C> {
    scope: &'a GoogleLiveSession<'host>,
    api: &'a GoogleRpc,
    cookies: C,
    shutdown: watch::Receiver<bool>,
    own: OwnState,
}

impl<C: CookieStore> Reporter<'_, '_, C> {
    async fn online(
        &mut self,
        channel: Ticket,
        desired: &mut watch::Receiver<ActivityInterests>,
        pings: &watch::Sender<Option<ActivityPing>>,
        interval: Duration,
    ) {
        let mut last = None;
        let mut scheduled = None;
        let mut refresh_at = Instant::now() + interval;
        let mut round = 0u64;
        let mut status = self.own.watch();
        let mut previous = status.borrow().availability;
        loop {
            let intent = desired.borrow_and_update().active;
            let view = *status.borrow_and_update();
            if intent != last {
                scheduled = intent.map(|_| Instant::now());
                last = intent;
            }
            if view.availability != previous {
                previous = view.availability;
                if intent == Some(true) {
                    pings.send_replace(None);
                    scheduled = (!view.availability.pending).then(|| {
                        if view.confirmed_write == Some(view.availability) {
                            refresh_at = Instant::now() + interval;
                            Instant::now()
                        } else {
                            Instant::now() + interval
                        }
                    });
                }
            }
            let (active, refresh, send) = tokio::select! {
                biased;
                changed = desired.wait_for(|value| value.active != intent) => {
                    if changed.is_err() { return; }
                    continue;
                }
                changed = status.wait_for(|value| value.availability != view.availability), if intent == Some(true) => {
                    if changed.is_err() { return; }
                    continue;
                }
                result = async {
                    let Some((deadline, active)) = scheduled.zip(intent) else {
                        return future::pending().await;
                    };
                    time::sleep_until(deadline).await;
                    let refresh = active && Instant::now() >= refresh_at;
                    (active, refresh, self.report(active, refresh).await)
                } => result,
            };
            if refresh {
                refresh_at = Instant::now() + interval;
            }
            scheduled = active.then(|| Instant::now() + interval);
            match send {
                Round::Retired => return,
                Round::Suppressed => {}
                Round::Sent => {
                    let Some(next) = round.checked_add(1) else {
                        return;
                    };
                    round = next;
                    pings.send_replace(Some(ActivityPing {
                        channel,
                        round,
                        active,
                    }));
                }
            }
        }
    }

    async fn report(&mut self, active: bool, refresh: bool) -> Round {
        if refresh && !self.refresh_availability().await {
            return Round::Retired;
        }
        let agenda = self.own.snapshot();
        if active
            && (agenda.availability.pending
                || !agenda.current.unwrap_or_default().permits_activity(now()))
        {
            return Round::Suppressed;
        }
        if self.scope.authorize().is_err() {
            return Round::Retired;
        }
        // A refused heartbeat still allows the current channel ping.
        let _ = self
            .api
            .call(
                RpcRequest {
                    method: "heartbeat",
                    body: heartbeat(active),
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: RESPONSE_LIMIT,
                },
                &mut self.cookies,
                self.shutdown.clone(),
            )
            .await;
        if *self.shutdown.borrow() || self.scope.authorize().is_err() {
            return Round::Retired;
        }
        Round::Sent
    }

    async fn refresh_availability(&mut self) -> bool {
        if self.scope.authorize().is_err() {
            return false;
        }
        let Some(revision) = self.own.read_revision(Part::Availability) else {
            return true;
        };
        let response = self
            .api
            .call(
                RpcRequest {
                    method: "get_self_user_status",
                    body: Vec::new(),
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: RESPONSE_LIMIT,
                },
                &mut self.cookies,
                self.shutdown.clone(),
            )
            .await;
        let at = now();
        let Ok(mut host) = self.scope.host() else {
            return false;
        };
        let Ok((account, _)) = host.provider_binding(self.scope.provider) else {
            return false;
        };
        let Some(status) = response
            .ok()
            .filter(|response| response.status == 200)
            .and_then(|response| {
                response
                    .candidates()
                    .find_map(|(_, body)| OwnStatus::decode(body.as_ref(), at))
            })
        else {
            return true;
        };
        if !equivalent(&status.member, &account.self_id) {
            host.close_provider(self.scope.provider);
            return false;
        }
        let view = self.own.snapshot();
        let Some(availability) = status.availability.filter(|value| {
            status.complete
                && Some(*value) != view.current
                && self.own.read_revision(Part::Availability) == Some(revision)
        }) else {
            return true;
        };
        let Some(event) = availability
            .event()
            .and_then(|event| serde_json::to_vec(&event).ok())
        else {
            return true;
        };
        let Ok(checkpoint) = host.provider_checkpoint(self.scope.provider) else {
            return false;
        };
        let id = format!("google-availability:{}", uuid::Uuid::new_v4());
        let committed = host
            .commit_provider(
                self.scope.provider,
                &ProviderDelivery {
                    id: &id,
                    events: &[&event],
                    previous_checkpoint: checkpoint.as_deref(),
                    checkpoint: checkpoint.as_deref(),
                    is_live: false,
                },
                at,
            )
            .is_ok();
        if committed {
            self.own.reconcile(availability);
        }
        committed
    }
}

enum Round {
    Retired,
    Suppressed,
    Sent,
}

fn heartbeat(active: bool) -> Vec<u8> {
    let update = proto::build(
        "HeartbeatRequest.PresenceUpdateRequest",
        [(1, Wire::EnumNumber(if active { 1 } else { 2 }))],
    );
    proto::build(
        "HeartbeatRequest",
        [
            (1, Wire::Message(build_header())),
            (2, Wire::Message(update)),
        ],
    )
    .encode_to_vec()
}

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}
