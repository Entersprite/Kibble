//! Moderation uses an addressed, versioned provider roster from this call.

use super::{
    Device, MALFORMED, RpcError, UPDATE, append_text, bytes, checked_fields, decode, device, field,
    number, scalar, text, update,
};
use crate::protobuf::read_varint;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

const BULK: &str = "MeetingDeviceService/BulkUpdateMeetingDevices";
const BLOCK: &str = "MeetingDeviceService/BlockUser";
const ROLE: &str = "MeetingDeviceService/ChangeMeetingRole";
const END: &str = "MeetingSpaceService/EndConference";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Action {
    Pin,
    Remove,
    SendToWaitingRoom,
    Block,
    Mute,
    AcknowledgeMute,
    RespondToWaiting,
    Role,
    EndConference,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Moderation {
    action: Action,
    #[serde(default)]
    targets: Vec<String>,
    enabled: Option<bool>,
    #[serde(default)]
    bulk: bool,
}

pub(super) struct Receipt {
    action: Action,
    targets: BTreeSet<String>,
    actor: String,
    enabled: bool,
    bulk: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Roster {
    rows: BTreeMap<String, Row>,
}

#[derive(PartialEq, Eq)]
struct Row {
    device: Device,
    role: Option<u64>,
    permissions: BTreeSet<u64>,
    user: Option<String>,
    waiting: bool,
}

impl Roster {
    pub(super) fn role(&self, name: &str) -> Option<u64> {
        self.rows
            .get(name)
            .filter(|_| self.joined_primary(name))?
            .role
    }

    pub(super) fn joined_primary(&self, name: &str) -> bool {
        self.rows
            .get(name)
            .is_some_and(|row| row.device.joined() && row.device.belongs_to(None))
    }

    pub(super) fn read(full: &[u8], space: &str) -> Result<Self, RpcError> {
        let mut rows = BTreeMap::new();
        for (entry, value) in checked_fields(full)? {
            if entry.number != 2 {
                continue;
            }
            if entry.wire_type != 2 || rows.len() >= 256 {
                return Err(MALFORMED);
            }
            let device = device(value, space)?;
            let role = scalar(value, 46).ok().flatten();
            let permissions = enums(value, 13).unwrap_or_default();
            let waiting = enums(value, 39).is_ok_and(|values| values.contains(&22));
            let user = field(value, 55)
                .ok()
                .flatten()
                .and_then(|profile| user_id(profile, 2))
                .or_else(|| user_id(value, 49));
            let row = Row {
                device,
                role,
                permissions,
                user,
                waiting,
            };
            if rows.insert(row.device.name.clone(), row).is_some() {
                return Err(MALFORMED);
            }
        }
        Ok(Self { rows })
    }

    fn allows(&self, command: &Moderation, actor: &str) -> bool {
        let action = command.action;
        let Some(own) = self
            .rows
            .get(actor)
            .filter(|own| own.device.joined() && own.device.belongs_to(None))
        else {
            return false;
        };
        let organizer = own.role == Some(1);
        let host = organizer || own.role == Some(5);
        let grant = match action {
            Action::Pin => host && own.permissions.contains(&82),
            Action::Remove | Action::Block => own.permissions.contains(&1),
            Action::SendToWaitingRoom => organizer && own.permissions.contains(&1),
            Action::Mute => host && (!command.bulk || organizer),
            Action::RespondToWaiting => {
                organizer || (host && !command.bulk && command.enabled == Some(true))
            }
            Action::Role => organizer,
            Action::EndConference => host,
            Action::AcknowledgeMute => return false,
        };
        grant
            && command.targets.iter().all(|target| {
                let Some(row) = self.rows.get(target).filter(|row| !row.device.deleted) else {
                    return false;
                };
                if action == Action::Pin {
                    return row.device.joined();
                }
                if target == actor || !row.device.belongs_to(None) {
                    return false;
                }
                match action {
                    Action::RespondToWaiting => {
                        row.device.state == 3
                            || (organizer
                                && command.enabled == Some(true)
                                && row.device.state == 13)
                    }
                    Action::Role => {
                        row.device.joined()
                            && row.role == Some(if command.enabled == Some(true) { 3 } else { 5 })
                    }
                    Action::Block => {
                        row.device.joined() && (own.user.is_none() || own.user != row.user)
                    }
                    Action::SendToWaitingRoom => {
                        row.device.joined() && row.role == Some(3) && row.waiting
                    }
                    _ => row.device.joined(),
                }
            })
    }
}

impl Moderation {
    pub(in crate::channel_http::meet) fn method(&self) -> &'static str {
        match self.action {
            Action::Block => BLOCK,
            Action::Role => ROLE,
            Action::EndConference => END,
            Action::Mute | Action::RespondToWaiting if self.bulk => BULK,
            _ => UPDATE,
        }
    }

    pub(super) fn requires_typed(method: &str) -> bool {
        matches!(method, BULK | BLOCK | ROLE | END)
    }

    pub(super) fn prepare(
        &self,
        space: &str,
        actor: &str,
        roster: Option<&Roster>,
    ) -> Option<(Receipt, Vec<u8>)> {
        let flagged = matches!(
            self.action,
            Action::Pin | Action::RespondToWaiting | Action::Role
        );
        let targeted = !matches!(self.action, Action::EndConference | Action::AcknowledgeMute);
        if flagged != self.enabled.is_some()
            || (self.bulk && !matches!(self.action, Action::Mute | Action::RespondToWaiting))
            || targeted == self.targets.is_empty()
            || self.targets.len() > if self.bulk { 256 } else { 1 }
        {
            return None;
        }
        let targets: BTreeSet<_> = self.targets.iter().cloned().collect();
        if targets.len() != self.targets.len()
            || (self.action != Action::AcknowledgeMute
                && !roster.is_some_and(|roster| roster.allows(self, actor)))
        {
            return None;
        }
        let enabled = self.enabled.unwrap_or_default();
        let payload = match self.action {
            Action::EndConference => named(space),
            Action::Block => named(&self.targets[0]),
            Action::Role => {
                let mut value = named(&self.targets[0]);
                number(&mut value, 2, if enabled { 5 } else { 3 });
                value
            }
            _ => self.device_update(space, actor, enabled),
        };
        Some((
            Receipt {
                action: self.action,
                targets,
                actor: actor.into(),
                enabled,
                bulk: self.bulk,
            },
            payload,
        ))
    }

    fn device_update(&self, space: &str, actor: &str, enabled: bool) -> Vec<u8> {
        let mut value = Vec::new();
        let mut mask = Vec::new();
        match self.action {
            Action::Pin => {
                if enabled {
                    bytes(&mut value, 52, b"\x08\x01");
                }
                append_text(&mut mask, 1, "spotlight_info");
            }
            Action::Mute | Action::AcknowledgeMute => {
                let requester = if self.action == Action::Mute {
                    named(actor)
                } else {
                    Vec::new()
                };
                bytes(&mut value, 12, &requester);
                append_text(&mut mask, 1, "audio_mute_request.by_meeting_device_id");
            }
            _ => {
                let state = if self.action == Action::RespondToWaiting {
                    if enabled { 1 } else { 4 }
                } else {
                    7
                };
                number(&mut value, 4, state);
                append_text(&mut mask, 1, "join_state");
                if self.action == Action::SendToWaitingRoom {
                    number(&mut value, 28, 9);
                    append_text(&mut mask, 1, "final_state_reason");
                }
            }
        }
        if !self.bulk {
            let mut target = named(self.targets.first().map_or(actor, String::as_str));
            target.extend(value);
            return update(&target, &mask);
        }
        let mut body = named(space);
        for name in &self.targets {
            append_text(&mut body, 2, name);
        }
        bytes(&mut body, 3, &value);
        bytes(&mut body, 4, &mask);
        body
    }
}

impl Receipt {
    /// Partial addressed results still reach Swift for its observed readback.
    pub(super) fn confirm(&self, space: &str, body: &[u8]) -> Result<bool, RpcError> {
        let body = decode(body)?;
        if self.action == Action::EndConference {
            return if body.is_empty() {
                Ok(true)
            } else {
                Err(MALFORMED)
            };
        }
        if self.bulk {
            self.confirm_bulk(space, &body)?;
        } else if matches!(self.action, Action::Block | Action::Role) {
            self.confirm_affected(space, &body)?;
        } else {
            let row = device(&body, space)?;
            if !self.matches(space, &row, &body)? {
                return Err(MALFORMED);
            }
        }
        Ok(false)
    }

    fn matches(&self, space: &str, row: &Device, value: &[u8]) -> Result<bool, RpcError> {
        if self.action == Action::AcknowledgeMute {
            return Ok(row.name == self.actor && requester(value, space)?.is_none());
        }
        if !self.targets.contains(&row.name) {
            return Ok(false);
        }
        Ok(match self.action {
            Action::Pin => true,
            Action::Remove | Action::SendToWaitingRoom => {
                let reason = scalar(value, 28)?;
                let removed = row.state == 7 && row.transfer != 2;
                if self.action == Action::SendToWaitingRoom {
                    row.state == 7 && reason == Some(9)
                        || (removed && row.deleted && reason.is_none())
                } else {
                    removed && reason.unwrap_or_default() == 0
                }
            }
            Action::Mute => requester(value, space)?.is_none_or(|name| name == self.actor),
            Action::RespondToWaiting => {
                if self.enabled {
                    row.joined()
                } else {
                    row.state == 4
                }
            }
            _ => false,
        })
    }

    fn confirm_affected(&self, space: &str, body: &[u8]) -> Result<(), RpcError> {
        let mut seen = BTreeSet::new();
        let mut role_observed = false;
        for (entry, value) in checked_fields(body)? {
            if entry.number != 1 {
                continue;
            }
            if entry.wire_type != 2 || seen.len() >= 256 {
                return Err(MALFORMED);
            }
            let row = device(value, space)?;
            if self.action == Action::Block && row.name == self.actor {
                return Err(MALFORMED);
            }
            if self.action == Action::Role && self.targets.contains(&row.name) {
                if scalar(value, 46)? != Some(if self.enabled { 5 } else { 3 }) {
                    return Err(MALFORMED);
                }
                role_observed = true;
            }
            if !seen.insert(row.name) {
                return Err(MALFORMED);
            }
        }
        if self.action == Action::Role && !seen.is_empty() && !role_observed {
            return Err(MALFORMED);
        }
        Ok(())
    }

    fn confirm_bulk(&self, space: &str, body: &[u8]) -> Result<(), RpcError> {
        let mut seen = BTreeSet::new();
        for (entry, value) in checked_fields(body)? {
            if entry.number != 1 {
                continue;
            }
            if entry.wire_type != 2 || seen.len() >= self.targets.len() {
                return Err(MALFORMED);
            }
            let address = text(value, 1)?;
            let name = match (field(value, 2)?, field(value, 3)?) {
                (None, Some(payload)) => {
                    let row = device(payload, space)?;
                    if address.is_some_and(|address| address != row.name)
                        || !self.matches(space, &row, payload)?
                    {
                        return Err(MALFORMED);
                    }
                    row.name
                }
                (Some(failure), None) => {
                    checked_fields(failure)?;
                    address.ok_or(MALFORMED)?.into()
                }
                _ => return Err(MALFORMED),
            };
            if !self.targets.contains(&name) || !seen.insert(name) {
                return Err(MALFORMED);
            }
        }
        Ok(())
    }
}

fn named(name: &str) -> Vec<u8> {
    let mut value = Vec::new();
    append_text(&mut value, 1, name);
    value
}

fn requester<'a>(value: &'a [u8], space: &str) -> Result<Option<&'a str>, RpcError> {
    match field(value, 12)? {
        Some(request) => {
            let name = text(request, 1)?;
            if name.is_some_and(|name| !super::valid_device(name, space)) {
                return Err(MALFORMED);
            }
            Ok(name)
        }
        None => Ok(None),
    }
}

fn user_id(value: &[u8], tag: u64) -> Option<String> {
    let value = text(value, tag).ok().flatten()?;
    let digits = value.trim_start_matches('0');
    (!digits.is_empty() && value.len() <= 32 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.into())
}

fn enums(value: &[u8], tag: u64) -> Result<BTreeSet<u64>, RpcError> {
    let mut result = BTreeSet::new();
    let mut count = 0;
    for (entry, mut bytes) in checked_fields(value)? {
        if entry.number != tag {
            continue;
        }
        if entry.wire_type == 0 {
            count += 1;
            result.insert(entry.varint);
        } else if entry.wire_type == 2 {
            while !bytes.is_empty() {
                let (value, end) = read_varint(bytes).ok_or(MALFORMED)?;
                count += 1;
                if count > 256 {
                    return Err(MALFORMED);
                }
                result.insert(value);
                bytes = &bytes[end..];
            }
        } else {
            return Err(MALFORMED);
        }
        if count > 256 {
            return Err(MALFORMED);
        }
    }
    Ok(result)
}
