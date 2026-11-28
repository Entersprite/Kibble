use super::{
    ControlHost, GoogleLiveSession, ProviderDelivery, ProviderIngressError,
    device_activity::ActivityLink, member_lookup, proto, web_url::https_avatar,
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    service_wire::host::{projection, records::identity},
    storage::Error,
};
use chrono::{DateTime, Utc};
use core::cell::RefCell;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    rc::Rc,
    string::String,
    time::{Duration, SystemTime},
    vec::Vec,
};
use tokio::{
    sync::{Notify, watch},
    time,
};

pub(super) const BATCH: usize = 64;
const MAX_QUEUED: usize = 16_384;
const MAX_REMEMBERED: usize = 16_384;
const RESPONSE_LIMIT: usize = 512 * 1024;
const RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(in crate::service_wire::host) struct Queue(Rc<QueueState>);

#[derive(Default)]
struct QueueState {
    state: RefCell<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    pending: BTreeMap<String, String>,
    remembered: BTreeSet<String>,
    order: VecDeque<String>,
    overflowed: bool,
}

impl Queue {
    pub fn enqueue(&self, members: impl IntoIterator<Item = String>) {
        let mut state = self.0.state.borrow_mut();
        let before = state.pending.len();
        for id in members {
            let key = identity(&id);
            if state.remembered.contains(&key) || state.pending.contains_key(&key) {
                continue;
            }
            if state.pending.len() >= MAX_QUEUED {
                state.overflowed = true;
                break;
            }
            state.pending.insert(key, id);
        }
        if before != state.pending.len() {
            self.0.changed.notify_one();
        }
    }

    async fn batch(&self) -> Vec<String> {
        loop {
            let ids: Vec<_> = self
                .0
                .state
                .borrow()
                .pending
                .values()
                .take(BATCH)
                .cloned()
                .collect();
            if !ids.is_empty() {
                return ids;
            }
            self.0.changed.notified().await;
        }
    }

    fn complete(&self, batch: &[String]) {
        let mut state = self.0.state.borrow_mut();
        for id in batch {
            let key = identity(id);
            state.pending.remove(&key);
            if state.remembered.insert(key.clone()) {
                state.order.push_back(key);
            }
        }
        while state.order.len() > MAX_REMEMBERED {
            if let Some(key) = state.order.pop_front() {
                state.remembered.remove(&key);
            }
        }
        if state.pending.is_empty() {
            state.overflowed = false;
        }
    }
}

pub(in crate::service_wire::host) struct Discovery {
    pub connection: watch::Receiver<Option<ActivityLink>>,
    pub queue: Queue,
}

impl Discovery {
    pub async fn run(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        mut cookies: impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut connection = self.connection.clone();
        let mut resource = None;
        loop {
            let channel = match connection.wait_for(Option::is_some).await {
                Ok(link) => link.expect("ready profile link").channel,
                Err(_) => return,
            };
            tokio::select! {
                biased;
                changed = connection.wait_for(|next| next.is_none_or(|next| next.channel != channel)) => {
                    if changed.is_err() { return; }
                }
                _ = self.discover(scope, api, &mut cookies, shutdown.clone(), &mut resource) => return,
            }
        }
    }

    async fn discover(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        resource: &mut Option<ProfileFailure>,
    ) -> Result<(), ProviderIngressError> {
        let mut retry = RETRY;
        loop {
            let batch = self.queue.batch().await;
            if *shutdown.borrow() {
                return Err(ProviderIngressError::Inactive);
            }
            scope
                .authorize()
                .map_err(|_| ProviderIngressError::Inactive)?;
            let outcome =
                read_profiles(api, cookies, shutdown.clone(), scope.xsrf_token, &batch).await;
            if *shutdown.borrow() {
                return Err(ProviderIngressError::Inactive);
            }
            match outcome {
                Ok(profiles) => {
                    let problem = if self.queue.0.state.borrow().overflowed {
                        Some(ProfileFailure::Capacity)
                    } else {
                        profiles.partial.then_some(ProfileFailure::Partial)
                    };
                    publish(scope, profiles.members, problem, resource)?;
                    self.queue.complete(&batch);
                    retry = RETRY;
                }
                Err(problem) => {
                    publish(scope, Vec::new(), Some(problem), resource)?;
                    time::sleep(retry).await;
                    retry = retry.saturating_mul(2).min(MAX_RETRY);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileFailure {
    Transport,
    Decode,
    Partial,
    Capacity,
}

impl ProfileFailure {
    pub(super) fn event(self) -> Value {
        let (kind, message) = match self {
            Self::Transport => ("transport", "Could not refresh member profiles."),
            Self::Decode => ("decoding", "The member profiles could not be read."),
            Self::Partial => ("decoding", "Some member profiles could not be read."),
            Self::Capacity => ("unknown", "Some member profiles could not be queued."),
        };
        json!({"type":kind,"message":message})
    }
}

pub(super) struct Profiles {
    pub members: Vec<Value>,
    partial: bool,
}

pub(super) async fn read_profiles(
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    xsrf: Option<&str>,
    ids: &[String],
) -> Result<Profiles, ProfileFailure> {
    let body = member_lookup(ids.iter().map(String::as_str));
    let response = api
        .call(
            RpcRequest {
                method: "get_members",
                body,
                xsrf_token: xsrf,
                maximum_response_bytes: RESPONSE_LIMIT,
            },
            cookies,
            shutdown,
        )
        .await
        .map_err(|_| ProfileFailure::Transport)?;
    if response.status != 200 {
        return Err(ProfileFailure::Transport);
    }
    let requested: BTreeMap<_, _> = ids.iter().map(|id| (identity(id), id.as_str())).collect();
    response
        .candidates()
        .find_map(|(_, bytes)| decode(bytes.as_ref(), &requested))
        .ok_or(ProfileFailure::Decode)
}

fn decode(body: &[u8], requested: &BTreeMap<String, &str>) -> Option<Profiles> {
    let response = proto::fields(proto::decode("GetMembersResponse", body).ok()?).ok()?;
    let response = Fields::new(&response);
    let mut members = Vec::new();
    let mut found = BTreeSet::new();
    let mut partial = false;
    for member in response.repeated(1) {
        if let Some(user) = member.nested(1) {
            partial |= !decode_user(&user, requested, &mut found, &mut members);
        } else {
            partial = true;
        }
    }
    for profile in response.repeated(2) {
        if let Some(user) = profile.nested(2).and_then(|member| member.nested(1)) {
            let assignment = profile
                .nested(1)
                .and_then(|id| id.nested(1))
                .and_then(|id| id.nested(1))
                .and_then(|id| id.text(1))
                .map(identity);
            let identity = user.nested(1).and_then(|id| id.text(1)).map(identity);
            if assignment.is_some() && assignment != identity {
                partial = true;
                continue;
            }
            partial |= !decode_user(&user, requested, &mut found, &mut members);
        } else {
            partial = true;
        }
    }
    Some(Profiles { members, partial })
}

fn decode_user(
    user: &Fields<'_, '_>,
    requested: &BTreeMap<String, &str>,
    found: &mut BTreeSet<String>,
    output: &mut Vec<Value>,
) -> bool {
    let Some(identity_fields) = user.nested(1) else {
        return false;
    };
    let Some(raw) = identity_fields.text(1).filter(|id| !id.is_empty()) else {
        return false;
    };
    let key = identity(raw);
    let Some(id) = requested.get(&key) else {
        return true;
    };
    if !found.insert(key) {
        return true;
    }
    output.push(mapped_user(user, &identity_fields, id));
    true
}

pub(super) fn embedded_user(user: &Fields<'_, '_>) -> Option<Value> {
    let identity = user.nested(1)?;
    let id = identity.text(1).filter(|id| !id.is_empty())?;
    Some(mapped_user(user, &identity, id))
}

fn mapped_user(user: &Fields<'_, '_>, identity_fields: &Fields<'_, '_>, id: &str) -> Value {
    let kind = match identity_fields.integer(2) {
        None | Some(0) => "human".into(),
        Some(1) => "app".into(),
        Some(kind) => format!("provider:{kind}"),
    };
    let mut member = json!({"id":id,"kind":kind});
    for (field, key) in [(2, "displayName"), (4, "email")] {
        if let Some(value) = user.text(field).filter(|value| !value.is_empty()) {
            member[key] = json!(value);
        }
    }
    if let Some(url) = user.text(3).and_then(https_avatar) {
        member["avatarURL"] = json!(url);
    }
    member
}

fn publish(
    scope: &GoogleLiveSession<'_>,
    members: Vec<Value>,
    problem: Option<ProfileFailure>,
    resource: &mut Option<ProfileFailure>,
) -> Result<(), ProviderIngressError> {
    let at = SystemTime::now().into();
    let mut host = scope.host().map_err(|_| Error::Conflict)?;
    let (_, binding) = host.provider_binding(scope.provider)?;
    let humans: Vec<_> = members
        .iter()
        .filter(|member| member["kind"] == "human")
        .filter_map(|member| member["id"].as_str().map(identity))
        .collect();
    let apps: BTreeSet<_> = members
        .iter()
        .filter(|member| member["kind"] == "app")
        .filter_map(|member| member["id"].as_str().map(identity))
        .collect();
    let mut events = Vec::new();
    if !members.is_empty() {
        events.push(json!({"type":"membersResolved","members":members}));
    }
    if *resource != problem {
        let status = if let Some(problem) = problem {
            json!({"resource":"profiles","phase":"failed","error":problem.event()})
        } else {
            json!({"resource":"profiles","phase":"ready"})
        };
        events.push(json!({"type":"resourceSyncChanged","syncStatus":status}));
    }
    let classification = if apps.is_empty() {
        Vec::new()
    } else {
        let rows = binding.database.read(projection::conversations)?;
        rows.into_iter()
            .filter_map(|mut row| {
                if row["kind"] != "directMessage"
                    || !row["members"].as_array().is_some_and(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .any(|id| apps.contains(&identity(id)))
                    })
                {
                    return None;
                }
                row["kind"] = json!("appDirectMessage");
                row.as_object_mut()?.remove("readPosition");
                Some(json!({"type":"conversationClassified","conversation":row}))
            })
            .collect()
    };
    commit(scope, &mut host, &events, at)?;
    for batch in classification.chunks(BATCH) {
        commit(scope, &mut host, batch, at)?;
    }
    let (_, binding) = host.provider_binding(scope.provider)?;
    binding.clients.remember_presence(humans.into_iter());
    *resource = problem;
    Ok(())
}

fn commit(
    scope: &GoogleLiveSession<'_>,
    host: &mut ControlHost,
    events: &[Value],
    at: DateTime<Utc>,
) -> Result<(), ProviderIngressError> {
    if events.is_empty() {
        return Ok(());
    }
    let frames = events
        .iter()
        .map(serde_json::to_vec)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Codec)?;
    let frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
    let checkpoint = host.provider_checkpoint(scope.provider)?;
    let id = format!("google-profiles:{}", uuid::Uuid::new_v4());
    host.commit_provider(
        scope.provider,
        &ProviderDelivery {
            id: &id,
            events: &frames,
            previous_checkpoint: checkpoint.as_deref(),
            checkpoint: checkpoint.as_deref(),
            is_live: false,
        },
        at,
    )?;
    Ok(())
}
