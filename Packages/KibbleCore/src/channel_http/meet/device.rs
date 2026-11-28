//! Meet device lifecycle under one resolved call. Provider names stay in the
//! lease. A platform driver supplies timing and local media readiness.

use super::{
    DeviceReply, RpcError, append_text, clean_text, field, numbered_token, valid_reference, varint,
};
use crate::{
    meet_data::media::{self, media_id as media_suffix},
    protobuf::read_field,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use std::{collections::BTreeSet, string::String, vec::Vec};

mod activities;
mod moderation;

pub(crate) const REGISTER: &str = "MeetingDeviceService/CreateMeetingDevice";
pub(crate) const UPDATE: &str = "MeetingDeviceService/UpdateMeetingDevice";
const MEDIA: &str = "MediaSessionService/CreateMediaSession";
const SECONDARY: &str = "MeetingDeviceService/CreateTokenForSecondary";
pub(crate) const COLLECTIONS: &str = "MeetingSpaceService/SyncMeetingSpaceCollections";
const MALFORMED: RpcError = RpcError::ResponseCredentials;

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Intent {
    Register {
        media_session: String,
        #[serde(default)]
        presentation: bool,
        #[serde(default)]
        supports_waiting_room: bool,
    },
    Join {
        device: String,
    },
    Leave {
        device: String,
    },
    Moderate {
        command: moderation::Moderation,
    },
    Activity {
        activity: activities::Command,
    },
}

impl Intent {
    pub(crate) fn method(&self) -> &'static str {
        match self {
            Self::Register { .. } => REGISTER,
            Self::Join { .. } | Self::Leave { .. } => UPDATE,
            Self::Moderate { command } => command.method(),
            Self::Activity { activity } => activity.method(),
        }
    }

    pub(crate) fn has_device_extension(&self) -> bool {
        self.method().starts_with("MeetingDeviceService/")
    }

    pub(crate) fn is_leave(&self) -> bool {
        matches!(self, Self::Leave { .. })
    }
}

pub(crate) struct Receiver {
    pub id: String,
    pub client_id: Option<String>,
}

pub(crate) struct Lifecycle {
    space: String,
    receiver: Option<Receiver>,
    media: BTreeSet<String>,
    fresh_media: BTreeSet<String>,
    primary: Slot,
    presenter: Slot,
    secondary_token: Option<String>,
    roster: Option<moderation::Roster>,
    roster_version: Option<u64>,
    activities: activities::State,
}

#[derive(Default)]
struct Slot {
    registration_sent: bool,
    busy: bool,
    device: Option<Registered>,
}

struct Registered {
    device: Device,
    media: String,
    attempted_join: bool,
    retry_acknowledged: bool,
    leave_sent: bool,
    version: Option<u64>,
}

#[derive(PartialEq, Eq)]
struct Device {
    name: String,
    state: u64,
    deleted: bool,
    transfer: u64,
    capture: u64,
    primary: Option<String>,
}

impl Device {
    fn joined(&self) -> bool {
        self.state == 1 && !self.deleted
    }

    fn belongs_to(&self, primary: Option<&str>) -> bool {
        self.primary.as_deref() == primary
            && if primary.is_some() {
                self.capture == 2
            } else {
                !matches!(self.capture, 2..=5)
            }
    }
}

pub(crate) struct Dispatch {
    presentation: bool,
    operation: Operation,
}

enum Operation {
    Register(String),
    Join,
    Leave,
    Moderate(moderation::Receipt),
    Activity(activities::Receipt),
}

impl Lifecycle {
    pub(crate) fn new(space: String, receiver: Option<Receiver>) -> Self {
        Self {
            space,
            receiver,
            media: BTreeSet::new(),
            fresh_media: BTreeSet::new(),
            primary: Slot::default(),
            presenter: Slot::default(),
            secondary_token: None,
            roster: None,
            roster_version: None,
            activities: activities::State::default(),
        }
    }

    pub(crate) fn allowed_raw(&self, method: &str, body: &[u8]) -> bool {
        if method == MEDIA {
            return media::client_configuration(body).is_ok();
        }
        if method == SECONDARY {
            return self.primary_joined()
                && field(body, 1).ok().flatten() == Some(self.space.as_bytes());
        }
        if method == UPDATE {
            return !self.primary.busy
                && self
                    .primary
                    .device
                    .as_ref()
                    .is_some_and(|row| row.device.state == 9 && is_ack(body, &row.device.name));
        }
        !moderation::Moderation::requires_typed(method)
            && !activities::Command::requires_typed(method)
    }

    pub(crate) fn prepare(
        &mut self,
        intent: &Intent,
        token: Option<&str>,
    ) -> Option<(Dispatch, Vec<u8>)> {
        let (presentation, operation, body) = match intent {
            Intent::Register {
                media_session,
                presentation,
                supports_waiting_room,
            } => {
                let suffix = media_suffix(media_session)?;
                if !self.fresh_media.contains(media_session) || !valid_space(&self.space) {
                    return None;
                }
                let slot = if *presentation {
                    if !self.primary_joined()
                        || self.secondary_token.as_deref() != token
                        || token.is_none()
                        || *supports_waiting_room
                    {
                        return None;
                    }
                    &self.presenter
                } else {
                    &self.primary
                };
                if slot.registration_sent || slot.busy {
                    return None;
                }
                let receiver = if *presentation {
                    None
                } else {
                    self.receiver.as_ref()
                };
                let body = register(&self.space, suffix, *supports_waiting_room, receiver);
                self.fresh_media.remove(media_session);
                if *presentation {
                    self.secondary_token = None;
                }
                (
                    *presentation,
                    Operation::Register(media_session.clone()),
                    body,
                )
            }
            Intent::Join { device } => {
                let (presentation, row) = self.address(device)?;
                if row.device.deleted
                    || matches!(row.device.state, 4 | 6 | 7 | 8 | 11)
                    || (row.attempted_join && !(row.device.state == 9 && row.retry_acknowledged))
                {
                    return None;
                }
                let body = join(
                    device,
                    media_suffix(&row.media)?,
                    presentation,
                    row.device.transfer == 3,
                );
                (presentation, Operation::Join, body)
            }
            Intent::Leave { device } => {
                let (presentation, row) = self.address(device)?;
                if row.leave_sent {
                    return None;
                }
                (presentation, Operation::Leave, leave(device))
            }
            Intent::Moderate { command } => {
                let actor = self
                    .primary
                    .device
                    .as_ref()
                    .filter(|row| row.device.joined() && !self.primary.busy)?;
                let (receipt, body) =
                    command.prepare(&self.space, &actor.device.name, self.roster.as_ref())?;
                (false, Operation::Moderate(receipt), body)
            }
            Intent::Activity { activity } => {
                let primary = self
                    .primary
                    .device
                    .as_ref()
                    .filter(|row| row.device.joined() && !self.primary.busy)?;
                let name = &primary.device.name;
                let roster = self.roster.as_ref();
                let actor = activities::Actor {
                    name,
                    role: roster.and_then(|rows| rows.role(name)),
                    roster,
                };
                let (receipt, body) = self.activities.prepare(activity, &self.space, actor)?;
                (false, Operation::Activity(receipt), body)
            }
        };
        let slot = self.slot(presentation);
        slot.busy = true;
        match &operation {
            Operation::Register(_) => slot.registration_sent = true,
            Operation::Join => {
                if let Some(row) = &mut slot.device {
                    row.attempted_join = true;
                    row.retry_acknowledged = false;
                }
            }
            Operation::Leave => {
                if let Some(row) = &mut slot.device {
                    row.leave_sent = true;
                }
            }
            Operation::Moderate(_) | Operation::Activity(_) => {}
        }
        Some((
            Dispatch {
                presentation,
                operation,
            },
            body,
        ))
    }

    pub(crate) fn abandoned(&mut self, dispatch: &Dispatch) {
        self.slot(dispatch.presentation).busy = false;
    }

    pub(crate) fn complete(
        &mut self,
        dispatch: Dispatch,
        reply: &DeviceReply,
        body: &[u8],
    ) -> Result<(), RpcError> {
        self.abandoned(&dispatch);
        if reply.status != 200 {
            // A received rejection is not a successful secondary registration.
            // Ambiguous server failures retain the spent slot until teardown.
            if dispatch.presentation
                && matches!(dispatch.operation, Operation::Register(_))
                && (400..500).contains(&reply.status)
            {
                self.presenter = Slot::default();
            }
            return Ok(());
        }
        match &dispatch.operation {
            Operation::Moderate(receipt) => {
                if receipt.confirm(&self.space, body)? {
                    self.primary.device = None;
                    self.roster = None;
                }
                return Ok(());
            }
            Operation::Activity(receipt) => return receipt.confirm(&self.space, body),
            _ => {}
        }
        let observed = device(&decode(body)?, &self.space)?;
        let (relation, slot) = if dispatch.presentation {
            (
                self.primary
                    .device
                    .as_ref()
                    .map(|row| row.device.name.as_str()),
                &mut self.presenter,
            )
        } else {
            (None, &mut self.primary)
        };
        match dispatch.operation {
            Operation::Register(media) => {
                let valid = if dispatch.presentation {
                    relation.is_some()
                        && observed.primary.as_deref() == relation
                        && Some(observed.name.as_str()) != relation
                } else {
                    observed.belongs_to(None)
                };
                if !valid {
                    return Err(MALFORMED);
                }
                slot.device = Some(Registered {
                    device: observed,
                    media,
                    attempted_join: false,
                    retry_acknowledged: false,
                    leave_sent: false,
                    version: None,
                });
            }
            Operation::Join | Operation::Leave => {
                let row = slot.device.as_mut().ok_or(MALFORMED)?;
                if row.device.name != observed.name {
                    return Err(MALFORMED);
                }
                if matches!(dispatch.operation, Operation::Leave) {
                    if observed.state != 6 {
                        return Err(MALFORMED);
                    }
                    slot.device = None;
                    if dispatch.presentation {
                        slot.registration_sent = false;
                    }
                } else {
                    if !observed.belongs_to(relation) {
                        return Err(MALFORMED);
                    }
                    if matches!(observed.state, 3 | 13) && !observed.deleted {
                        let version = reply
                            .etag
                            .as_deref()
                            .and_then(|etag| etag.split('-').next())
                            .and_then(|version| version.parse::<u64>().ok())
                            .filter(|version| *version <= i64::MAX as u64);
                        row.version = row.version.max(version);
                    }
                    row.device = observed;
                }
            }
            Operation::Moderate(_) | Operation::Activity(_) => unreachable!(),
        }
        Ok(())
    }

    pub(crate) fn observe(
        &mut self,
        method: &str,
        request: &[u8],
        reply: &DeviceReply,
        body: &[u8],
    ) {
        if reply.status != 200 {
            return;
        }
        match method {
            MEDIA if self.media.len() < 256 => {
                if let Some(name) = decode(body)
                    .ok()
                    .and_then(|data| {
                        let session = media::session(&data).ok()?;
                        Some(String::from(session.name))
                    })
                    .filter(|name| self.media.insert(name.clone()))
                {
                    self.fresh_media.insert(name);
                }
            }
            SECONDARY => {
                self.secondary_token = decode(body).ok().and_then(|bytes| {
                    let value = text(&bytes, 1).ok().flatten()?;
                    numbered_token(value)?;
                    Some(value.into())
                });
            }
            COLLECTIONS if field(request, 1).ok().flatten() == Some(self.space.as_bytes()) => {
                if let Ok(decoded) = decode(body) {
                    let _ = self.collections(&decoded, field(request, 3) == Ok(Some(&[])));
                    self.activities.observe(&self.space, request, &decoded);
                }
            }
            UPDATE => {
                let _ = self.acknowledged(request, body);
            }
            _ => {}
        }
    }

    fn slot(&mut self, presentation: bool) -> &mut Slot {
        if presentation {
            &mut self.presenter
        } else {
            &mut self.primary
        }
    }

    fn address(&self, name: &str) -> Option<(bool, &Registered)> {
        valid_device(name, &self.space).then_some(())?;
        [(false, &self.primary), (true, &self.presenter)]
            .into_iter()
            .find_map(|(presentation, slot)| {
                slot.device
                    .as_ref()
                    .filter(|row| !slot.busy && row.device.name == name)
                    .map(|row| (presentation, row))
            })
    }

    fn primary_joined(&self) -> bool {
        self.primary
            .device
            .as_ref()
            .is_some_and(|row| row.device.joined())
    }

    fn acknowledged(&mut self, request: &[u8], body: &[u8]) -> Result<(), RpcError> {
        let target = field(request, 1)?.ok_or(MALFORMED)?;
        let address = text(target, 1)?.ok_or(MALFORMED)?;
        let observed = device(&decode(body)?, &self.space)?;
        let row = self
            .primary
            .device
            .as_mut()
            .filter(|row| row.device.name == address)
            .ok_or(MALFORMED)?;
        if row.device.state != 9
            || observed.name != address
            || !observed.belongs_to(None)
            || observed.deleted
        {
            return Err(MALFORMED);
        }
        row.device = observed;
        row.retry_acknowledged = true;
        Ok(())
    }

    fn collections(&mut self, body: &[u8], requested_roster: bool) -> Result<(), RpcError> {
        let Some(full) = full_collection(body, 2)? else {
            return Ok(());
        };
        let version = collection_version(full)?;
        if requested_roster {
            if self.roster_version.is_none_or(|last| version > last) {
                self.roster_version = Some(version);
                self.roster = moderation::Roster::read(full, &self.space).ok();
            } else if self.roster_version == Some(version)
                && self.roster != moderation::Roster::read(full, &self.space).ok()
            {
                // Conflicting reads of one revision cannot grant moderator authority.
                self.roster = None;
            }
        }
        let mut seen = BTreeSet::new();
        let mut observed = None;
        let Some(row) = &mut self.primary.device else {
            return Ok(());
        };
        if self.primary.busy
            || !matches!(row.device.state, 3 | 9 | 13)
            || row.version.is_some_and(|previous| version < previous)
        {
            return Ok(());
        }
        for (field, value) in checked_fields(full)? {
            if field.number == 2 {
                if field.wire_type != 2 || seen.len() >= 256 {
                    return Err(MALFORMED);
                }
                let name = text(value, 1)?.ok_or(MALFORMED)?;
                if !seen.insert(name) {
                    return Err(MALFORMED);
                }
                if name == row.device.name {
                    observed = Some(device(value, &self.space)?);
                }
            }
        }
        if let Some(observed) = observed.filter(|device| device.belongs_to(None)) {
            if row.version == Some(version)
                && (observed.state != row.device.state || observed.deleted)
            {
                return Ok(());
            }
            if row.device.state == 9 && !matches!(observed.state, 1 | 9) {
                return Ok(());
            }
            row.device = observed;
            row.version = Some(version);
        }
        Ok(())
    }
}

fn full_collection(body: &[u8], tag: u64) -> Result<Option<&[u8]>, RpcError> {
    crate::meet_data::activities::full(body, tag, true).map_err(|_| MALFORMED)
}

fn collection_version(full: &[u8]) -> Result<u64, RpcError> {
    crate::meet_data::activities::version(full, true).map_err(|_| MALFORMED)
}

fn is_ack(body: &[u8], name: &str) -> bool {
    let Some(target) = field(body, 1).ok().flatten() else {
        return false;
    };
    let Ok(fields) = checked_fields(target) else {
        return false;
    };
    let mut expected = Vec::new();
    append_text(&mut expected, 1, name);
    let mut seen = BTreeSet::new();
    for (field, value) in fields {
        if field.number != 41 || field.wire_type != 2 {
            continue;
        }
        let Ok(Some(kind @ (1..=5 | 8..=10))) = scalar(value, 1) else {
            return false;
        };
        if !seen.insert(kind) {
            return false;
        }
        let mut ack = Vec::new();
        number(&mut ack, 1, kind);
        number(&mut ack, 2, 2);
        bytes(&mut expected, 41, &ack);
    }
    let mut request = Vec::new();
    bytes(&mut request, 1, &expected);
    !seen.is_empty() && request == body
}

fn register(space: &str, media: &str, waiting_room: bool, receiver: Option<&Receiver>) -> Vec<u8> {
    let mut device = Vec::new();
    number(&mut device, 4, 2);
    append_text(&mut device, 22, media);
    number(&mut device, 25, 1);
    number(&mut device, 38, 1);
    if waiting_room {
        bytes(&mut device, 39, &[22]);
    }
    let mut body = Vec::new();
    append_text(&mut body, 1, space);
    bytes(&mut body, 2, &device);
    if let Some(receiver) = receiver {
        append_text(&mut body, 4, &receiver.id);
        if let Some(client_id) = &receiver.client_id {
            append_text(&mut body, 5, client_id);
        }
    }
    body
}

fn join(name: &str, media: &str, presentation: bool, transfer_pending: bool) -> Vec<u8> {
    let mut device = Vec::new();
    append_text(&mut device, 1, name);
    number(&mut device, 4, 1);
    append_text(&mut device, 22, media);
    number(&mut device, 25, if presentation { 2 } else { 1 });
    number(&mut device, 38, 1);
    let mut mask = Vec::new();
    for path in [
        "cloud_session_id",
        "join_state",
        "media_capture_type",
        "participation_mode",
    ] {
        append_text(&mut mask, 1, path);
    }
    if transfer_pending && !presentation {
        append_text(&mut mask, 1, "transfer");
    }
    update(&device, &mask)
}

fn leave(name: &str) -> Vec<u8> {
    let mut device = Vec::new();
    append_text(&mut device, 1, name);
    number(&mut device, 4, 6);
    update(&device, b"\x0a\x0ajoin_state")
}

fn update(device: &[u8], mask: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    bytes(&mut body, 1, device);
    bytes(&mut body, 2, mask);
    body
}

fn number(output: &mut Vec<u8>, tag: u64, value: u64) {
    varint(output, tag << 3);
    varint(output, value);
}

fn bytes(output: &mut Vec<u8>, tag: u64, payload: &[u8]) {
    varint(output, tag << 3 | 2);
    varint(output, payload.len() as u64);
    output.extend_from_slice(payload);
}

fn valid_space(space: &str) -> bool {
    space.strip_prefix("spaces/").is_some_and(valid_reference)
}

fn valid_device(name: &str, space: &str) -> bool {
    valid_space(space)
        && name
            .split_once("/devices/")
            .is_some_and(|(address, device)| address == space && valid_reference(device))
}

fn decode(body: &[u8]) -> Result<Vec<u8>, RpcError> {
    STANDARD.decode(body.trim_ascii()).map_err(|_| MALFORMED)
}

fn device(body: &[u8], space: &str) -> Result<Device, RpcError> {
    let name = text(body, 1)?
        .filter(|name| valid_device(name, space))
        .ok_or(MALFORMED)?;
    let deleted = scalar(body, 9)?.unwrap_or_default();
    let primary = text(body, 21)?;
    if deleted > 1
        || primary.is_some_and(|primary| primary == name || !valid_device(primary, space))
    {
        return Err(MALFORMED);
    }
    Ok(Device {
        name: name.into(),
        state: scalar(body, 4)?.unwrap_or_default(),
        deleted: deleted == 1,
        transfer: scalar(body, 54)?.unwrap_or_default(),
        capture: scalar(body, 25)?.unwrap_or_default(),
        primary: primary.map(String::from),
    })
}

fn text(body: &[u8], tag: u64) -> Result<Option<&str>, RpcError> {
    field(body, tag)?
        .map(|value| clean_text(value).ok_or(MALFORMED))
        .transpose()
}

fn scalar(mut body: &[u8], tag: u64) -> Result<Option<u64>, RpcError> {
    let mut value = None;
    while !body.is_empty() {
        let field = read_field(body).ok_or(MALFORMED)?;
        if field.number == tag && (field.wire_type != 0 || value.replace(field.varint).is_some()) {
            return Err(MALFORMED);
        }
        body = &body[field.end..];
    }
    Ok(value)
}

fn checked_fields(mut body: &[u8]) -> Result<Vec<(crate::protobuf::Field, &[u8])>, RpcError> {
    let mut result = Vec::new();
    while !body.is_empty() {
        let field = read_field(body).ok_or(MALFORMED)?;
        if result.len() >= 4096 {
            return Err(MALFORMED);
        }
        result.push((field, &body[field.payload_start..field.end]));
        body = &body[field.end..];
    }
    Ok(result)
}
