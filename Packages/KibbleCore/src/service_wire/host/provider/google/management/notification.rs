use super::super::{
    ProviderDelivery, activity, conversation_id, history::identifier, labels::Requests, proto,
    recovery::build_header, writes::group_id,
};
use super::{
    ManagementRequest, invalid, mapping, overloaded,
    wire::{Group, decoding, unknown_notification_level},
};
use crate::{
    channel_http::CookieStore,
    pblite::{Fields, Value as Pblite},
    service::Failure,
    service_wire::{
        EventCursor, OperationFailure, Request,
        host::{
            journal, projection,
            provider::query::unchanged_since,
            provider_failure,
            records::equivalent,
            refusal,
            runtime::{Status, now},
        },
        parse_deadline,
    },
    storage::{Error, Storage},
};
use chrono::{DateTime, TimeDelta, Utc};
use prost_reflect::{
    DynamicMessage, Value as Wire,
    prost::{
        Message,
        encoding::{self, DecodeContext, WireType},
    },
};
use serde_json::{Value, json};
use std::{format, string::String, sync::Arc, vec, vec::Vec};
use tokio::sync::Mutex;

const MAX_MUTE_DAYS: i64 = 120;

pub(super) struct Write {
    id: String,
    group: DynamicMessage,
    change: Change,
    lane: Arc<Mutex<()>>,
}

enum Change {
    Level(i32),
    Unmute,
    Mute(Option<DateTime<Utc>>),
}

impl Write {
    pub fn decode(
        request: &Request,
        status: &mut Status,
        at: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let id = identifier(&request.payload["conversationID"])?;
        let group = group_id(id).ok_or_else(invalid)?;
        let change = if request.operation == "setNotificationSetting" {
            if id.starts_with("dm/") {
                return Err(unsupported());
            }
            let level = match request.payload["level"].as_str() {
                Some("always") => 4,
                Some("lessWithNewThreads") => 5,
                Some("less") => 2,
                Some("never") => 3,
                Some(_) => return Err(unsupported()),
                None => return Err(invalid()),
            };
            Change::Level(level)
        } else {
            let pause = &request.payload["pause"];
            match pause["type"].as_str() {
                Some("off") => Change::Unmute,
                Some("untilResumed") => Change::Mute(None),
                Some("until") => {
                    let date = parse_deadline(pause["date"].as_str().ok_or_else(invalid)?)
                        .map_err(|_| invalid())?;
                    validate_expiry(date, at)?;
                    Change::Mute(Some(date))
                }
                Some(_) => return Err(unsupported()),
                None => return Err(invalid()),
            }
        };
        Ok(Self {
            id: id.into(),
            group,
            change,
            lane: status.mutation_lanes.lane(id, None),
        })
    }

    fn allows(&self, kind: &Value) -> bool {
        match self.change {
            Change::Level(_) => kind == "space",
            _ => matches!(
                kind.as_str(),
                Some("space" | "directMessage" | "groupDirectMessage")
            ),
        }
    }

    fn payload(&self, before: &Group, at: DateTime<Utc>) -> Result<Vec<u8>, OperationFailure> {
        let (mut settings, state, expiry) = match self.change {
            Change::Level(level) => (
                proto::build("GroupNotificationSettings", [(2, Wire::EnumNumber(level))])
                    .encode_to_vec(),
                1,
                None,
            ),
            Change::Unmute => (without_mute(before.notification_bytes()?)?, 1, None),
            Change::Mute(expiry) => (without_mute(before.notification_bytes()?)?, 2, expiry),
        };
        let mut fields = vec![(1, Wire::EnumNumber(state))];
        if let Some(expiry) = expiry {
            validate_expiry(expiry, at)?;
            let millis = expiry.timestamp() * 1000
                + i64::from((expiry.timestamp_subsec_nanos() + 500_000) / 1_000_000);
            let timestamp = proto::build(
                "ComGoogleProtobufTimestamp",
                [
                    (1, Wire::I64(millis.div_euclid(1000))),
                    (2, Wire::I32(millis.rem_euclid(1000) as i32 * 1_000_000)),
                ],
            );
            fields.push((2, Wire::Message(timestamp)));
        }
        let mute = proto::build("GroupNotificationSettings.MuteSettings", fields);
        encoding::message::encode(3, &mute, &mut settings);
        Ok(settings)
    }
}

impl ManagementRequest {
    pub(super) async fn write_notification(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        write: &Write,
        caller_present: impl Fn() -> bool,
    ) -> Result<Value, OperationFailure> {
        let _lane = write.lane.try_lock().map_err(|_| overloaded())?;
        if !caller_present() {
            return Err(overloaded());
        }
        let baseline = self.notification_baseline(requests, &write.id)?;
        let before = requests
            .group_details(&write.group, &write.id)
            .await?
            .ok_or_else(decoding)?;
        let conversation = mapping::conversation(&before, &write.id, baseline.row.clone(), now());
        if before.state != 2 || !write.allows(&conversation["kind"]) {
            return Err(unsupported());
        }
        verify_read_state(&before, &write.id, &self.self_id)?;
        let wanted = write.payload(&before, now())?;
        let expected = SettingsSnapshot::decode(&wanted)?;
        if !caller_present() {
            return Err(overloaded());
        }
        self.check_notification_baseline(requests, &write.id, &baseline)?;

        let mut request = Vec::new();
        encoding::message::encode(1, &write.group, &mut request);
        encoding::bytes::encode(2, &wanted, &mut request);
        encoding::message::encode(100, &build_header(), &mut request);
        requests
            .call_bytes(
                "update_group_notification_settings",
                "UpdateGroupNotificationSettingsResponse",
                request,
                true,
            )
            .await?;

        // An acknowledgement only starts readback. Capture it against the
        // latest projection, while preserving the original removal fence.
        self.check_notification_scope(requests, &write.id, &baseline)?;
        let readback_baseline = self.notification_baseline(requests, &write.id)?;
        let after = requests
            .group_details(&write.group, &write.id)
            .await?
            .ok_or_else(decoding)?;
        verify_read_state(&after, &write.id, &self.self_id)?;
        let confirmed = SettingsSnapshot::decode(&after.notification_bytes()?)?;
        let at = now();
        if after.state != 2 || !expected.matches(&confirmed) {
            return Err(unconfirmed());
        }
        let event = confirmed.event(&write.id, at).ok_or_else(unconfirmed)?;
        self.commit_notification(requests, &write.id, &readback_baseline, &event, at)?;
        Ok(json!({}))
    }

    fn notification_baseline(
        &self,
        requests: &Requests<'_, '_, impl CookieStore>,
        id: &str,
    ) -> Result<Baseline, OperationFailure> {
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        self.binding(&mut host)?
            .database
            .read(|storage| {
                Ok(Baseline {
                    cursor: journal::checkpoint(storage, &self.provider.account)?,
                    row: projection::conversation_row(storage, id)?,
                })
            })
            .map_err(|_| provider_failure())
    }

    fn check_notification_baseline(
        &self,
        requests: &Requests<'_, '_, impl CookieStore>,
        id: &str,
        baseline: &Baseline,
    ) -> Result<(), OperationFailure> {
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        let stable = self
            .binding(&mut host)?
            .database
            .read(|storage| baseline.current(storage, id, None))
            .map_err(|_| provider_failure())?;
        if stable { Ok(()) } else { Err(changed()) }
    }

    fn check_notification_scope(
        &self,
        requests: &Requests<'_, '_, impl CookieStore>,
        id: &str,
        baseline: &Baseline,
    ) -> Result<(), OperationFailure> {
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        let stable = self
            .binding(&mut host)?
            .database
            .read(|storage| {
                unchanged_since(storage, &baseline.cursor, |event| removed_or_gap(event, id))
            })
            .map_err(|_| provider_failure())?;
        if stable { Ok(()) } else { Err(changed()) }
    }

    fn commit_notification(
        &self,
        requests: &Requests<'_, '_, impl CookieStore>,
        id: &str,
        baseline: &Baseline,
        event: &Value,
        at: DateTime<Utc>,
    ) -> Result<(), OperationFailure> {
        let mut host = requests.scope.host().map_err(|_| overloaded())?;
        let current = self
            .binding(&mut host)?
            .database
            .read(|storage| baseline.current(storage, id, Some(event)))
            .map_err(|_| provider_failure())?;
        if !current {
            return Err(unconfirmed());
        }
        let checkpoint = host
            .provider_checkpoint(&self.provider)
            .map_err(|_| provider_failure())?;
        let frame = serde_json::to_vec(event).map_err(|_| provider_failure())?;
        let batch = format!("google-notification-setting:{}", uuid::Uuid::new_v4());
        host.commit_provider(
            &self.provider,
            &ProviderDelivery {
                id: &batch,
                events: &[&frame],
                previous_checkpoint: checkpoint.as_deref(),
                checkpoint: checkpoint.as_deref(),
                is_live: false,
            },
            at,
        )
        .map_err(|_| provider_failure())?;
        Ok(())
    }
}

struct Baseline {
    cursor: EventCursor,
    row: Option<Value>,
}

impl Baseline {
    fn current(
        &self,
        storage: &Storage<'_>,
        id: &str,
        expected: Option<&Value>,
    ) -> Result<bool, Error> {
        let scoped = |value: &Value| value.as_str().is_some_and(|actual| equivalent(actual, id));
        let snapshot_differs = |row: &Value| {
            let Some(before) = &self.row else {
                return true;
            };
            if row["kind"] != before["kind"] {
                return true;
            }
            if let Some(expected) = expected {
                if row["notificationLevel"] == expected["notificationLevel"]
                    && row["isMuted"] == expected["muted"]
                    && same_expiry(&row["notificationMuteUntil"], &expected["muteUntil"])
                {
                    return false;
                }
            }
            row["notificationLevel"] != before["notificationLevel"]
                || row["isMuted"] != before["isMuted"]
                || !same_expiry(
                    &row["notificationMuteUntil"],
                    &before["notificationMuteUntil"],
                )
        };
        unchanged_since(storage, &self.cursor, |event| {
            if removed_or_gap(event, id) {
                return true;
            }
            match event["type"].as_str() {
                Some("conversationNotificationSettingsChanged")
                    if scoped(&event["conversationID"]) =>
                {
                    expected.is_none_or(|expected| echo_differs(event, expected))
                }
                Some("conversationUpdated" | "conversationClassified") => {
                    let row = &event["conversation"];
                    scoped(&row["id"]) && snapshot_differs(row)
                }
                Some("conversationsChanged") => event["conversations"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| scoped(&row["id"])))
                    .map_or(self.row.is_some(), snapshot_differs),
                _ => false,
            }
        })
    }
}

fn echo_differs(event: &Value, expected: &Value) -> bool {
    (!event["notificationLevel"].is_null()
        && event["notificationLevel"] != expected["notificationLevel"])
        || (!event["muted"].is_null()
            && (event["muted"] != expected["muted"]
                || !same_expiry(&event["muteUntil"], &expected["muteUntil"])))
}

fn same_expiry(left: &Value, right: &Value) -> bool {
    let time = |value: &Value| value.as_str().and_then(|raw| parse_deadline(raw).ok());
    left == right
        || time(left)
            .zip(time(right))
            .is_some_and(|(left, right)| left == right)
}

fn removed_or_gap(event: &Value, id: &str) -> bool {
    let scoped = |value: &Value| value.as_str().is_some_and(|actual| equivalent(actual, id));
    match event["type"].as_str() {
        Some("conversationRemoved") => scoped(&event["conversationID"]),
        Some("historyInvalidated") => event["conversationIDs"]
            .as_array()
            .is_none_or(|ids| ids.iter().any(scoped)),
        Some("gap") => {
            event["scope"]["type"] != "conversation" || scoped(&event["scope"]["conversationID"])
        }
        _ => false,
    }
}

fn verify_read_state(
    group: &Group,
    conversation: &str,
    viewer: &str,
) -> Result<(), OperationFailure> {
    if let Some(address) = group.fields().nested(12).and_then(|state| state.nested(1)) {
        if address.nested(2).is_some_and(|group| {
            !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation))
        }) || address
            .nested(1)
            .and_then(|user| user.text(1))
            .is_some_and(|id| !id.is_empty() && !equivalent(id, viewer))
        {
            return Err(decoding());
        }
    }
    Ok(())
}

fn without_mute(settings: Vec<u8>) -> Result<Vec<u8>, OperationFailure> {
    // Replace the mute message while forwarding every other setting exactly as received.
    let mut retained = Vec::with_capacity(settings.len());
    let mut remaining = settings.as_slice();
    while !remaining.is_empty() {
        let start = remaining;
        let (field, kind) = encoding::decode_key(&mut remaining).map_err(|_| decoding())?;
        encoding::skip_field(kind, field, &mut remaining, DecodeContext::default())
            .map_err(|_| decoding())?;
        if (field, kind) != (3, WireType::LengthDelimited) {
            retained.extend_from_slice(&start[..start.len() - remaining.len()]);
        }
    }
    Ok(retained)
}

struct SettingsSnapshot {
    settings: Pblite<'static>,
    level: Option<u64>,
    mute: [i64; 3],
}

impl SettingsSnapshot {
    fn decode(raw: &[u8]) -> Result<Self, OperationFailure> {
        let settings =
            proto::fields(proto::decode("GroupNotificationSettings", raw).map_err(|_| decoding())?)
                .map_err(|_| decoding())?;
        let fields = Fields::new(&settings);
        // Closed protobuf enums keep unknown numbers separately in the Swift decoder.
        let level =
            unknown_notification_level(raw).or_else(|| fields.integer(2).map(|value| value as u64));
        let mute = fields.nested(3);
        let expiry = mute.as_ref().and_then(|mute| mute.nested(2));
        let read_expiry = |field| {
            expiry
                .as_ref()
                .and_then(|expiry| expiry.integer(field))
                .unwrap_or_default()
        };
        let mute = [
            mute.as_ref()
                .and_then(|mute| mute.integer(1))
                .unwrap_or_default(),
            read_expiry(1),
            read_expiry(2),
        ];
        Ok(Self {
            settings,
            level,
            mute,
        })
    }

    fn matches(&self, actual: &Self) -> bool {
        self.level == actual.level && self.mute == actual.mute
    }

    fn event(&self, id: &str, at: DateTime<Utc>) -> Option<Value> {
        let mut settings = activity::notification_values(&Fields::new(&self.settings), at)?;
        settings.level = self.level.map(activity::notification_level);
        settings.event(id)
    }
}

fn validate_expiry(expiry: DateTime<Utc>, at: DateTime<Utc>) -> Result<(), OperationFailure> {
    let past = expiry <= at;
    if past || expiry - at > TimeDelta::days(MAX_MUTE_DAYS) {
        return Err(provider_problem(
            "Choose a time in the future, up to 120 days away.",
        ));
    }
    Ok(())
}

fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}

fn unconfirmed() -> OperationFailure {
    provider_problem("The service did not confirm the conversation notification setting.")
}

fn changed() -> OperationFailure {
    provider_problem("The conversation setting changed. Check it before saving again.")
}

fn provider_problem(message: &str) -> OperationFailure {
    OperationFailure {
        code: "providerFailure".into(),
        details: Some(json!({"type":"unknown","message":message})),
    }
}
