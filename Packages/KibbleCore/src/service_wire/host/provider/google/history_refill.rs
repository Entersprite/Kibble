use super::{GoogleLiveSession, ProviderDelivery, history, message_read::group};
use crate::{
    channel_http::{ActivityInterests, CookieStore, GoogleRpc},
    service_wire::host::{
        projection::{conversations, has_conversation, history_event, recent_history},
        records::identity,
        runtime::now,
    },
};
use chrono::{DateTime, Utc};
use core::cell::RefCell;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    rc::Rc,
    string::String,
    vec::Vec,
};
use tokio::sync::watch;

const WINDOW: i64 = 30 * 24 * 60 * 60;
const PARALLEL: usize = 3;
const MAX_HEADS: usize = 4096;

#[derive(Clone)]
pub(in crate::service_wire::host) struct Queue {
    demand: Rc<RefCell<Demand>>,
    changes: watch::Sender<()>,
}

#[derive(Default)]
pub(in crate::service_wire::host) struct Demand {
    scan: bool,
    replay: bool,
    all: bool,
    invalidated: BTreeSet<String>,
}

impl Demand {
    pub fn rescan(&mut self) {
        self.scan = true;
    }

    pub fn invalidate_all(&mut self) {
        self.all = true;
        self.invalidated.clear();
    }

    pub fn invalidate(&mut self, scope: &str) {
        if !self.all {
            self.invalidated.insert(identity(scope));
            if self.invalidated.len() >= MAX_HEADS {
                self.invalidate_all();
            }
        }
    }

    fn empty(&self) -> bool {
        !self.scan && !self.replay && !self.all && self.invalidated.is_empty()
    }
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            demand: Rc::default(),
            changes: watch::channel(()).0,
        }
    }
}

impl Queue {
    pub fn enqueue(&self, demand: Demand) {
        if demand.empty() {
            return;
        }
        let mut pending = self.demand.borrow_mut();
        pending.scan |= demand.scan;
        pending.replay |= demand.replay;
        if demand.all {
            pending.invalidate_all();
        }
        for id in demand.invalidated {
            pending.invalidate(&id);
        }
        self.changes.send_replace(());
    }

    pub fn replay(&self) {
        self.enqueue(Demand {
            replay: true,
            ..Demand::default()
        });
    }

    pub async fn run<C: CookieStore + Clone>(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: C,
        mut connection: watch::Receiver<Option<super::device_activity::ActivityLink>>,
        mut selected: watch::Receiver<ActivityInterests>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut changes = self.changes.subscribe();
        let mut memo = BTreeMap::<String, Completed>::new();
        let mut replay: u64 = 0;
        let mut next = true;
        let mut failures = 0;
        let mut running = false;
        let mut groups = BTreeSet::new();
        loop {
            if !next {
                tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|stop| *stop) => return,
                    result = connection.changed() => if result.is_err() { return; },
                    result = selected.changed() => {
                        if result.is_err() { return; }
                        if selected.borrow_and_update().groups == groups { continue; }
                    },
                    result = changes.changed() => if result.is_err() { return; },
                }
            }
            next = false;
            let ready = connection.borrow_and_update().is_some();
            groups.clone_from(&selected.borrow_and_update().groups);
            changes.borrow_and_update();
            let Demand {
                replay: refresh,
                all,
                invalidated,
                ..
            } = core::mem::take(&mut *self.demand.borrow_mut());
            if all {
                memo.clear();
            } else {
                memo.retain(|id, _| !invalidated.contains(id));
            }
            if refresh {
                replay = replay.wrapping_add(1);
            }
            if !ready || *shutdown.borrow() {
                if *shutdown.borrow() {
                    return;
                }
                continue;
            }
            let Some(candidates) = candidates(scope, &groups) else {
                continue;
            };
            let visible: BTreeSet<_> = candidates
                .iter()
                .map(|candidate| candidate.key.as_str())
                .collect();
            memo.retain(|key, _| visible.contains(key.as_str()));
            let candidates = candidates
                .into_iter()
                .filter_map(|candidate| {
                    let completed = memo
                        .get(&candidate.key)
                        .filter(|completed| completed.head == candidate.head);
                    match completed {
                        Some(completed) if completed.replay == replay => None,
                        Some(_) => Some((candidate, true)),
                        None => Some((candidate, false)),
                    }
                })
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                if running {
                    progress(scope, false, failures);
                    running = false;
                }
                failures = 0;
                continue;
            }
            if !running {
                progress(scope, true, 0);
                running = true;
            }
            let mut started = false;
            for batch in candidates.chunks(PARALLEL) {
                if *shutdown.borrow() {
                    return;
                }
                if started
                    && (connection.has_changed().unwrap_or(false)
                        || selected.borrow().groups != groups
                        || changes.has_changed().unwrap_or(false))
                {
                    next = true;
                    break;
                }
                started = true;
                let work = stream::iter(batch.iter().map(|(candidate, warm)| {
                    let mut rpc_cookies = cookies.clone();
                    let mut metadata_cookies = cookies.clone();
                    let shutdown = shutdown.clone();
                    async move {
                        let success = if *warm {
                            cached(scope, &candidate.id)
                        } else {
                            history::refill(
                                scope,
                                api,
                                &mut rpc_cookies,
                                &mut metadata_cookies,
                                shutdown,
                                &candidate.id,
                            )
                            .await
                            .is_ok()
                        };
                        (candidate, success)
                    }
                }))
                .buffer_unordered(PARALLEL);
                tokio::pin!(work);
                while let Some((candidate, success)) = work.next().await {
                    if success {
                        if memo.len() >= MAX_HEADS && !memo.contains_key(&candidate.key) {
                            memo.pop_first();
                        }
                        memo.insert(
                            candidate.key.clone(),
                            Completed {
                                head: candidate.head.clone(),
                                replay,
                            },
                        );
                    } else {
                        failures += 1;
                    }
                }
            }
            if !next {
                progress(scope, false, failures);
                failures = 0;
                running = false;
            }
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Head {
    activity: Option<DateTime<Utc>>,
    latest: Option<DateTime<Utc>>,
}

struct Completed {
    head: Head,
    replay: u64,
}

struct Candidate {
    id: String,
    key: String,
    head: Head,
    viewed: bool,
}

fn candidates(scope: &GoogleLiveSession<'_>, watched: &BTreeSet<String>) -> Option<Vec<Candidate>> {
    use crate::service_wire::parse_deadline;
    let mut host = scope.host().ok()?;
    let (_, binding) = host.provider_binding(scope.provider).ok()?;
    let rows = binding.database.read(conversations).ok()?;
    let oldest = now() - chrono::TimeDelta::seconds(WINDOW);
    let watched: BTreeSet<_> = watched.iter().map(|id| identity(id)).collect();
    let mut candidates: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            group(id)?;
            let key = identity(id);
            let viewed = watched.contains(&key);
            let date = |key| row[key].as_str().and_then(|at| parse_deadline(at).ok());
            let activity = date("lastActivity");
            let recent = row["kind"] != "meetChat" && activity.is_some_and(|at| at >= oldest);
            (viewed || recent).then(|| Candidate {
                id: id.into(),
                key,
                viewed,
                head: Head {
                    activity,
                    latest: date("latestMainMessageAt"),
                },
            })
        })
        .collect();
    candidates.sort_by(|left, right| {
        right
            .viewed
            .cmp(&left.viewed)
            .then_with(|| right.head.activity.cmp(&left.head.activity))
            .then_with(|| left.id.cmp(&right.id))
    });
    Some(candidates)
}

fn cached(scope: &GoogleLiveSession<'_>, conversation: &str) -> bool {
    let event = (|| {
        let mut host = scope.host().ok()?;
        let (_, binding) = host.provider_binding(scope.provider).ok()?;
        let rows = binding
            .database
            .read(|storage| {
                has_conversation(storage, conversation)?
                    .then(|| recent_history(storage, conversation))
                    .transpose()
            })
            .ok()??;
        Some(history_event(conversation, rows))
    })();
    event.is_some_and(|event| publish(scope, &event))
}

fn progress(scope: &GoogleLiveSession<'_>, running: bool, failures: usize) {
    let _ = publish(
        scope,
        &json!({
            "type":"mentionBackfillChanged","backfill":{"running":running,"failedConversations":failures}
        }),
    );
}

fn publish(scope: &GoogleLiveSession<'_>, event: &Value) -> bool {
    (|| {
        let mut host = scope.host().ok()?;
        let checkpoint = host.provider_checkpoint(scope.provider).ok()?;
        let event = serde_json::to_vec(event).ok()?;
        host.commit_provider(
            scope.provider,
            &ProviderDelivery {
                id: &format!("google-refill:{}", uuid::Uuid::new_v4()),
                events: &[&event],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            now(),
        )
        .ok()?;
        Some(())
    })()
    .is_some()
}
