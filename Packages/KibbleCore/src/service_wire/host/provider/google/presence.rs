use super::own_status::{Part, Revision};
use super::{
    GoogleLiveSession, ProviderDelivery, ProviderIngressError, device_activity::ActivityLink,
    own_status::dnd_expiry, proto, recovery::build_header, rich_message::Emoji,
};
use crate::{
    channel_http::{ActivityInterests, CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    protobuf,
    service_wire::{
        encode_deadline,
        host::{
            projection::{PresenceMember, presence_members},
            records::{equivalent, identity},
        },
    },
    storage::Error,
};
use chrono::{DateTime, TimeDelta, Utc};
use prost_reflect::{Value as Wire, prost::Message};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    time::{Duration, SystemTime},
    vec::Vec,
};
use tokio::{
    sync::watch,
    time::{self, Instant},
};

const MAX_MEMBERS_PER_REQUEST: usize = 64;
const RESPONSE_LIMIT: usize = 256 * 1024;
const FIRST_RETRY: Duration = Duration::from_secs(10);
const ABSENT: &str = "absent";

pub(in crate::service_wire::host) struct PresencePolling {
    pub connection: watch::Receiver<Option<ActivityLink>>,
    pub desired: watch::Receiver<ActivityInterests>,
    pub interval: Duration,
}

impl PresencePolling {
    pub async fn run(
        &self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: impl CookieStore,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut connection = self.connection.clone();
        let mut poll = Poll {
            scope,
            api,
            cookies,
            shutdown,
            desired: self.desired.clone(),
            failed: false,
        };
        loop {
            let channel = match connection.wait_for(Option::is_some).await {
                Ok(link) => link.expect("ready presence link").channel,
                Err(_) => return,
            };
            tokio::select! {
                biased;
                changed = connection.wait_for(|next| next.is_none_or(|next| next.channel != channel)) => {
                    if changed.is_err() { return; }
                }
                _ = poll.online(self.interval) => return,
            }
        }
    }
}

struct Poll<'a, 'host, C> {
    scope: &'a GoogleLiveSession<'host>,
    api: &'a GoogleRpc,
    cookies: C,
    shutdown: watch::Receiver<bool>,
    desired: watch::Receiver<ActivityInterests>,
    failed: bool,
}

impl<C: CookieStore> Poll<'_, '_, C> {
    async fn online(&mut self, interval: Duration) -> Result<(), ProviderIngressError> {
        let mut seen = BTreeSet::new();
        let mut next = Instant::now();
        let first_retry = FIRST_RETRY.min(interval);
        let mut retry = first_retry;
        loop {
            let selected = self.desired.borrow_and_update().presence_targets();
            let full = next <= Instant::now();
            let requested: BTreeSet<_> = if full {
                selected.clone()
            } else {
                selected.difference(&seen).cloned().collect()
            };
            seen = selected;
            if full || !requested.is_empty() {
                let members = self.targets(&requested, full)?;
                let succeeded = self.poll(&members).await?;
                if full {
                    next = Instant::now() + if succeeded { interval } else { retry };
                } else if !succeeded {
                    next = next.min(Instant::now() + retry);
                }
                if !succeeded {
                    retry = retry.saturating_mul(2).min(interval);
                    self.set_failed(true)?;
                } else if full {
                    retry = first_retry;
                    self.set_failed(false)?;
                }
                continue;
            }
            tokio::select! {
                ready = self.desired.wait_for(|desired| {
                    !desired.presence.union(&desired.discovered_presence).eq(seen.iter())
                }) => {
                    if ready.is_err() { return Ok(()); }
                }
                _ = time::sleep_until(next) => {},
            }
        }
    }

    fn targets(
        &self,
        requested: &BTreeSet<String>,
        full: bool,
    ) -> Result<Vec<String>, ProviderIngressError> {
        let mut host = self.scope.host().map_err(|_| Error::Conflict)?;
        let (_, binding) = host.provider_binding(self.scope.provider)?;
        let mut targets = Vec::new();
        let mut unique = BTreeSet::new();
        binding.database.read(|storage| {
            presence_members(storage, |member| {
                let key = identity(&member.id);
                if (1..=1024).contains(&member.id.len())
                    && (full && member.directory || requested.contains(&key))
                    && unique.insert(key)
                {
                    targets.push(member.id);
                }
            })
        })?;
        Ok(targets)
    }

    async fn poll(&mut self, members: &[String]) -> Result<bool, ProviderIngressError> {
        let mut succeeded = true;
        for batch in members.chunks(MAX_MEMBERS_PER_REQUEST) {
            if *self.shutdown.borrow() {
                return Err(ProviderIngressError::Inactive);
            }
            let selected = self.desired.borrow().presence_targets();
            let current: BTreeSet<_> = self.targets(&selected, true)?.into_iter().collect();
            let ids: Vec<_> = batch
                .iter()
                .filter(|id| current.contains(*id))
                .cloned()
                .collect();
            if ids.is_empty() {
                continue;
            }
            let status_read = self
                .scope
                .own_state()?
                .and_then(|state| state.read_revision(Part::Custom));
            let response = self
                .api
                .call(
                    RpcRequest {
                        method: "get_user_presence",
                        body: request(&ids),
                        xsrf_token: self.scope.xsrf_token,
                        maximum_response_bytes: RESPONSE_LIMIT,
                    },
                    &mut self.cookies,
                    self.shutdown.clone(),
                )
                .await;
            let at = now();
            let answer = response
                .ok()
                .filter(|response| response.status == 200)
                .and_then(|response| {
                    response
                        .candidates()
                        .find_map(|(_, body)| decode(body.as_ref(), at))
                });
            let answered = answer.is_some();
            let applicable = self.project(&ids, answer, at, status_read)?;
            succeeded &= answered || !applicable;
        }
        Ok(succeeded)
    }

    fn project(
        &self,
        ids: &[String],
        answer: Option<BTreeMap<String, Report>>,
        at: DateTime<Utc>,
        status_read: Option<Revision>,
    ) -> Result<bool, ProviderIngressError> {
        if *self.shutdown.borrow() {
            return Err(ProviderIngressError::Inactive);
        }
        let selected = self.desired.borrow().presence_targets();
        let requested: BTreeSet<_> = ids.iter().map(String::as_str).collect();
        let mut host = self.scope.host().map_err(|_| Error::Conflict)?;
        let (account, binding) = host.provider_binding(self.scope.provider)?;
        let current_status_read = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.own_state.read_revision(Part::Custom));
        let can_project_self = status_read.is_some() && status_read == current_status_read;
        let mut presence = Vec::new();
        let mut statuses = Vec::new();
        let mut applicable = false;
        binding.database.read(|storage| {
            presence_members(storage, |member| {
                let key = identity(&member.id);
                if requested.contains(member.id.as_str())
                    && (member.directory || selected.contains(&key))
                {
                    applicable = true;
                    let report = answer.as_ref().and_then(|answer| answer.get(&key));
                    presence.extend(presence_event(&member, report));
                    if can_project_self || !equivalent(&member.id, &account.self_id) {
                        statuses.extend(status_event(&member, report));
                    }
                }
            })
        })?;
        presence.extend(statuses);
        self.commit(&mut host, presence, at)?;
        Ok(applicable)
    }

    fn set_failed(&mut self, failed: bool) -> Result<(), ProviderIngressError> {
        if failed == self.failed {
            return Ok(());
        }
        let mut host = self.scope.host().map_err(|_| Error::Conflict)?;
        let mut status =
            json!({"resource":"presence","phase":if failed { "failed" } else { "ready" }});
        if failed {
            status["error"] =
                json!({"type":"transport","message":"Could not refresh member presence."});
        }
        self.commit(
            &mut host,
            std::vec![json!({"type":"resourceSyncChanged","syncStatus":status})],
            now(),
        )?;
        self.failed = failed;
        Ok(())
    }

    fn commit(
        &self,
        host: &mut super::ControlHost,
        events: Vec<Value>,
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
        let events: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let checkpoint = host.provider_checkpoint(self.scope.provider)?;
        let id = format!("google-presence:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            self.scope.provider,
            &ProviderDelivery {
                id: &id,
                events: &events,
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            at,
        )?;
        Ok(())
    }
}

#[derive(Default)]
struct Report {
    presence: Option<String>,
    until: Option<DateTime<Utc>>,
    status: Option<Value>,
}

fn request(ids: &[String]) -> Vec<u8> {
    let members = ids
        .iter()
        .map(|id| Wire::Message(proto::build("UserId", [(1, Wire::String(id.clone()))])))
        .collect();
    proto::build(
        "GetUserPresenceRequest",
        [
            (1, Wire::List(members)),
            (2, Wire::Bool(true)),
            (3, Wire::Bool(true)),
            (100, Wire::Message(build_header())),
        ],
    )
    .encode_to_vec()
}

fn decode(body: &[u8], at: DateTime<Utc>) -> Option<BTreeMap<String, Report>> {
    let mut answers = BTreeMap::<String, Report>::new();
    for raw in proto::repeated_parts(body, 1).ok()? {
        let entry = proto::fields(proto::decode("UserPresence", raw).ok()?).ok()?;
        let fields = Fields::new(&entry);
        let Some(id) = fields
            .nested(1)
            .and_then(|id| id.text(1))
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let report = answers.entry(identity(id)).or_default();
        let user_status = fields.nested(5);
        let dnd = user_status.as_ref().and_then(|status| status.nested(2));
        let in_dnd = fields.integer(3) == Some(2)
            || dnd.as_ref().and_then(|status| status.integer(1)) == Some(2);
        if in_dnd {
            report.presence = Some("doNotDisturb".into());
        } else if let Some(presence) = presence_name(&fields, raw) {
            report.presence = Some(presence);
        }
        report.until = dnd
            .filter(|_| in_dnd)
            .and_then(|value| dnd_expiry(&value, at));
        if let Some(status) = user_status {
            report.status = Some(custom_status(&status, at).unwrap_or(Value::Null));
        }
    }
    Some(answers)
}

fn presence_name(fields: &Fields<'_, '_>, mut raw: &[u8]) -> Option<String> {
    if let Some(number) = fields.integer(2) {
        return Some(
            match number {
                0 => "UNDEFINED_PRESENCE",
                1 => "active",
                2 => "inactive",
                3 => "UNKNOWN",
                4 => "SHARING_DISABLED",
                _ => return Some(format!("presence={number}")),
            }
            .into(),
        );
    }
    let mut unknown = None;
    while let Some(field) = protobuf::read_field(raw) {
        if field.number == 2 && field.wire_type == 0 {
            unknown = Some(field.varint);
        }
        raw = &raw[field.end..];
    }
    unknown.map(|value| format!("presence={value}"))
}

pub(super) fn custom_status(status: &Fields<'_, '_>, at: DateTime<Utc>) -> Option<Value> {
    let custom = status.nested(6)?;
    let expiry = custom
        .integer(3)
        .filter(|time| *time > 0)
        .and_then(DateTime::from_timestamp_micros);
    if expiry.is_some_and(|until| until <= at) {
        return None;
    }
    let mut fields = Map::new();
    let emoji = custom.nested(4);
    if let Some(text) = emoji
        .as_ref()
        .and_then(|emoji| emoji.text(1))
        .filter(|text| !text.is_empty())
        .or_else(|| custom.text(2).filter(|text| !text.is_empty()))
    {
        fields.insert("emoji".into(), json!(text));
    }
    if let Some(custom_emoji) = emoji.and_then(|emoji| emoji.nested(2)) {
        if let Some(emoji) = Emoji::new(&custom_emoji) {
            fields.insert("customEmojiShortcode".into(), json!(emoji.shortcode));
            fields.insert("customEmoji".into(), emoji.value(true));
        } else if let Some(shortcode) = custom_emoji.text(3).filter(|text| !text.is_empty()) {
            fields.insert("customEmojiShortcode".into(), json!(shortcode));
        }
    }
    if let Some(text) = custom.text(1).filter(|text| !text.is_empty()) {
        fields.insert("text".into(), json!(text));
    }
    if fields.is_empty() {
        return None;
    }
    if let Some(date) = expiry.and_then(|until| encode_deadline(until).ok()) {
        fields.insert("expiresAt".into(), json!(date));
    }
    Some(Value::Object(fields))
}

fn presence_event(member: &PresenceMember, report: Option<&Report>) -> Option<Value> {
    let presence = report
        .and_then(|report| report.presence.as_deref())
        .or(member.presence.as_ref().map(|_| ABSENT))?;
    let until = report.and_then(|report| report.until);
    let close_expiry = match (until, member.do_not_disturb_until) {
        (None, None) => true,
        (Some(next), Some(previous)) => (next - previous).abs() <= TimeDelta::seconds(5),
        _ => false,
    };
    if member.presence.as_deref() == Some(presence) && close_expiry {
        return None;
    }
    let mut event = json!({"type":"presenceChanged","member":member.id,"presence":presence});
    if let Some(date) = until.and_then(|until| encode_deadline(until).ok()) {
        event["doNotDisturbUntil"] = json!(date);
    }
    Some(event)
}

fn status_event(member: &PresenceMember, report: Option<&Report>) -> Option<Value> {
    let status = match report {
        Some(report) => report.status.as_ref()?,
        None => &Value::Null,
    };
    (member.status.as_ref().unwrap_or(&Value::Null) != status)
        .then(|| json!({"type":"statusChanged","member":member.id,"status":status}))
}

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}
