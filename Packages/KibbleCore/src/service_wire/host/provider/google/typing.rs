use super::{
    GoogleLiveSession, device_activity::ActivityLink, proto, recovery::build_header,
    writes::group_id,
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    service_wire::host::clients::{TypingTarget, TypingWatch},
};
use prost_reflect::{Value as Wire, prost::Message};
use std::{collections::BTreeMap, time::Duration, vec::Vec};
use tokio::{sync::watch, time};

pub(in crate::service_wire::host) struct Typing {
    pub connection: watch::Receiver<Option<ActivityLink>>,
    pub clients: TypingWatch,
}

impl Typing {
    pub async fn run(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        mut cookies: impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut connection = self.connection.clone();
        let mut revision = self.clients.revision.clone();
        let applied = &self.clients.applied;
        let mut published = BTreeMap::new();
        loop {
            if *shutdown.borrow() {
                return;
            }
            let online = connection.borrow_and_update().is_some();
            let current = *revision.borrow_and_update();
            let desired = scope
                .host()
                .ok()
                .and_then(|mut host| host.desired_typing(scope.provider));
            let Some(desired) = desired else { return };
            let stop = published.keys().find(|target| {
                !desired.claims.contains_key(*target) || desired.withdrawals.contains(*target)
            });
            let start = desired.claims.iter().find(|(target, version)| {
                published.get(*target).is_none_or(|sent| sent < *version)
            });
            let action = stop
                .map(|target| (target, None))
                .or_else(|| start.map(|(target, version)| (target, Some(*version))));
            if let Some((target, version)) = action.filter(|_| online) {
                let target = target.clone();
                let active = version.is_some();
                let Some(body) = body(&target, active) else {
                    // A canonical local conversation without a provider group has
                    // no typing RPC address. Its expiry still withdraws the claim.
                    if let Some(version) = version {
                        published.insert(target, version);
                    } else {
                        published.remove(&target);
                    }
                    continue;
                };
                if active {
                    // Even an indeterminate start can have reached Google. Keep
                    // a stop obligation before awaiting any network result.
                    published.entry(target.clone()).or_insert(0);
                    applied.send_if_modified(|state| state.issued.insert(target.clone()));
                }
                let response = api
                    .call(
                        RpcRequest {
                            method: "set_typing_state",
                            body,
                            xsrf_token: scope.xsrf_token,
                            maximum_response_bytes: 64 * 1024,
                        },
                        &mut cookies,
                        shutdown.clone(),
                    )
                    .await;
                if response.is_ok_and(|response| {
                    response.status == 200
                        && response.candidates().any(|(_, bytes)| {
                            proto::decode("SetTypingStateResponse", bytes.as_ref()).is_ok()
                        })
                }) {
                    if let Some(version) = version {
                        published.insert(target, version);
                    } else {
                        published.remove(&target);
                        if let Ok(mut host) = scope.host() {
                            host.confirm_typing_stop(scope.provider, &target);
                        }
                        applied.send_if_modified(|state| state.issued.remove(&target));
                    }
                } else {
                    // Allow a stop to supersede a refused start without waiting
                    // for its retry interval. A failed stop is still owed.
                    tokio::select! {
                        _ = shutdown.wait_for(|stopped| *stopped) => return,
                        result = revision.changed() => if result.is_err() { return; },
                        _ = time::sleep(Duration::from_secs(1)) => {},
                    }
                }
                continue;
            }
            if action.is_none() {
                applied.send_if_modified(|state| {
                    let changed = state.revision != current;
                    state.revision = current;
                    changed
                });
            }
            tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => return,
                result = revision.changed() => if result.is_err() { return; },
                result = connection.changed() => if result.is_err() { return; },
            }
        }
    }
}

fn body(target: &TypingTarget, active: bool) -> Option<Vec<u8>> {
    let group = group_id(&target.conversation)?;
    let context = match &target.thread {
        None => (1, Wire::Message(group)),
        Some(thread) => (
            2,
            Wire::Message(proto::build(
                "TopicId",
                [(2, Wire::String(thread.clone())), (3, Wire::Message(group))],
            )),
        ),
    };
    Some(
        proto::build(
            "SetTypingStateRequest",
            [
                (1, Wire::EnumNumber(if active { 1 } else { 2 })),
                (2, Wire::Message(proto::build("TypingContext", [context]))),
                (100, Wire::Message(build_header())),
            ],
        )
        .encode_to_vec(),
    )
}
