//! The active and saved Meet host policies, shared by the provider and host adapter.

#[path = "host_actions.rs"]
mod actions;
pub use actions::{ActionPolicy, action_mask, before_snapshot, visit_actions};

use super::{
    Error,
    Value::{Bytes, Message, Number},
    dcrpc, emit, fields, numeric, payload, present, valid,
};
use crate::protobuf::read_varint;

#[derive(Clone, Copy)]
#[repr(u8)]
#[cfg_attr(
    feature = "service-runtime",
    derive(serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub enum Preset {
    Open = 1,
    Trusted,
    Restricted,
}

impl Preset {
    pub fn from_value(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::Open),
            2 => Some(Self::Trusted),
            3 => Some(Self::Restricted),
            _ => None,
        }
    }

    pub fn mask(self) -> u8 {
        1 << (self as u8 - 1)
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
#[cfg_attr(
    feature = "service-runtime",
    derive(serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub enum Setting {
    Management = 1,
    Reactions,
    ChatMessages,
    ScreenSharing,
    Microphone,
    Camera,
    AllowJoiningBeforeHost,
    AllowJoinRequests,
}

impl Setting {
    pub fn from_value(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Management,
            2 => Self::Reactions,
            3 => Self::ChatMessages,
            4 => Self::ScreenSharing,
            5 => Self::Microphone,
            6 => Self::Camera,
            7 => Self::AllowJoiningBeforeHost,
            8 => Self::AllowJoinRequests,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
pub enum Change {
    Setting(Setting, bool),
    Access(Preset),
}

#[derive(Clone, Copy, Default)]
pub struct SpacePolicy<'a> {
    pub management: Option<bool>,
    pub reactions_locked: Option<bool>,
    pub chat: Option<bool>,
    pub chat_with_default: Option<bool>,
    pub screen: Option<bool>,
    pub microphone: Option<bool>,
    pub camera: Option<bool>,
    pub waiting_room: Option<bool>,
    pub joining_before_host: Option<bool>,
    pub join_requests: Option<bool>,
    pub preset: Option<Preset>,
    pub presets: u8,
    pub saved_chat: Option<bool>,
    pub saved_chat_with_default: Option<bool>,
    pub saved_screen: Option<bool>,
    pub saved_joining_before_host: Option<bool>,
    pub saved_join_requests: Option<bool>,
    pub saved_preset: Option<Preset>,
    pub continuous_chat: Option<&'a str>,
}

fn leaf(data: &[u8], tag: u64) -> Option<&[u8]> {
    payload(data, tag).ok().flatten()
}

fn scalar(data: &[u8], tag: u64) -> Option<u64> {
    numeric(data, tag).ok().flatten()
}

fn bool_value(value: u64) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn default_bool(data: &[u8], tag: u64) -> Option<bool> {
    bool_value(numeric(data, tag).ok()?.unwrap_or_default())
}

fn inverse_default(data: &[u8], tag: u64) -> Option<bool> {
    default_bool(data, tag).map(|locked| !locked)
}

fn chat(value: Option<u64>, including_default: bool) -> Option<bool> {
    match value {
        Some(1) if including_default => Some(true),
        Some(2) => Some(true),
        Some(3) => Some(false),
        _ => None,
    }
}

fn requests(value: u64) -> Option<bool> {
    match value {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

pub fn observe(space: &[u8]) -> SpacePolicy<'_> {
    let info = leaf(space, 6);
    let active = info.and_then(|info| leaf(info, 11));
    let saved = leaf(space, 15);
    let current_chat = active.and_then(|row| scalar(row, 38));
    let saved_chat = saved.and_then(|row| scalar(row, 36));
    let saved_joining = saved.and_then(|row| scalar(row, 10)).and_then(bool_value);
    let preset = active
        .and_then(|row| scalar(row, 12))
        .and_then(Preset::from_value);
    SpacePolicy {
        management: active
            .and_then(|row| default_bool(row, 7).zip(default_bool(row, 9)))
            .map(|(managed, _)| managed),
        reactions_locked: active.map(|row| scalar(row, 9) == Some(1)),
        chat: chat(current_chat, false),
        chat_with_default: chat(current_chat, true),
        screen: active.and_then(|row| inverse_default(row, 3)),
        microphone: active.and_then(|row| inverse_default(row, 5)),
        camera: active.and_then(|row| inverse_default(row, 6)),
        waiting_room: active.and_then(|row| scalar(row, 22)).and_then(bool_value),
        joining_before_host: active.and_then(|row| match numeric(row, 11) {
            Ok(Some(value)) => bool_value(value),
            Ok(None) if saved_joining == Some(false) => Some(false),
            _ => None,
        }),
        join_requests: active
            .filter(|row| {
                matches!(preset, Some(Preset::Trusted | Preset::Restricted))
                    && matches!(numeric(row, 49), Ok(None | Some(0 | 1)))
            })
            .and_then(|row| scalar(row, 40))
            .and_then(requests),
        preset,
        presets: info
            .and_then(|info| available_presets(info, true).ok())
            .unwrap_or_default(),
        saved_chat: chat(saved_chat, false),
        saved_chat_with_default: chat(saved_chat, true),
        saved_screen: saved.and_then(|row| inverse_default(row, 4)),
        saved_joining_before_host: saved_joining,
        saved_join_requests: saved.and_then(|row| scalar(row, 38)).and_then(requests),
        saved_preset: saved
            .and_then(|row| scalar(row, 11))
            .and_then(Preset::from_value),
        continuous_chat: info
            .and_then(|row| leaf(row, 34))
            .and_then(|row| dcrpc::text(row, 1).ok())
            .filter(|value| space_id(value)),
    }
}

fn space_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn known_preset(value: u64) -> u8 {
    Preset::from_value(value).map_or(0, Preset::mask)
}

pub fn available_presets(info: &[u8], bound_legacy_entries: bool) -> Result<u8, Error> {
    valid(info)?;
    if present(info, 51) {
        return structured_presets(info);
    }
    let mut entries = 0;
    let mut values = 0;
    let mut allowed = 0;
    for (field, mut packed) in fields(info).filter(|(value, _)| value.number == 27) {
        entries += 1;
        if bound_legacy_entries && entries > 32 {
            return Err(Error::Malformed);
        }
        match field.wire_type {
            0 => {
                values += 1;
                allowed |= known_preset(field.varint);
            }
            2 => {
                while !packed.is_empty() {
                    let (value, end) = read_varint(packed).ok_or(Error::Malformed)?;
                    values += 1;
                    allowed |= known_preset(value);
                    if values > 32 {
                        return Err(Error::Malformed);
                    }
                    packed = packed.get(end..).ok_or(Error::Malformed)?;
                }
            }
            _ => return Err(Error::Malformed),
        }
        if values > 32 {
            return Err(Error::Malformed);
        }
    }
    Ok(allowed)
}

fn structured_presets(info: &[u8]) -> Result<u8, Error> {
    let mut seen = [None; 32];
    let mut allowed = 0;
    for (index, (field, row)) in fields(info)
        .filter(|(value, _)| value.number == 51)
        .enumerate()
    {
        if field.wire_type != 2 {
            return Err(Error::Malformed);
        }
        let preset = scalar(row, 1).ok_or(Error::Malformed)?;
        let state = scalar(row, 2).ok_or(Error::Malformed)?;
        if seen.iter().flatten().any(|&value| value == preset) {
            return Err(Error::Malformed);
        }
        *seen.get_mut(index).ok_or(Error::Malformed)? = Some(preset);
        if state == 1 {
            allowed |= known_preset(preset);
        }
    }
    Ok(allowed)
}

pub fn allows_change(current: &[u8], organizer: bool, change: Change) -> bool {
    let Some(info) = leaf(current, 6) else {
        return false;
    };
    let Change::Setting(setting, _) = change else {
        return match change {
            Change::Access(preset) => {
                organizer
                    && available_presets(info, false).is_ok_and(|bits| bits & preset.mask() != 0)
            }
            Change::Setting(..) => false,
        };
    };
    let Some(active) = leaf(info, 11) else {
        return false;
    };
    let (Some(management), Some(_)) = (default_bool(active, 7), default_bool(active, 9)) else {
        return false;
    };
    match setting {
        Setting::Management => organizer || management,
        Setting::Reactions => management,
        Setting::ChatMessages => management && matches!(scalar(active, 38), Some(1..=3)),
        Setting::ScreenSharing => management && default_bool(active, 3).is_some(),
        Setting::Microphone => management && default_bool(active, 5).is_some(),
        Setting::Camera => management && default_bool(active, 6).is_some(),
        Setting::AllowJoiningBeforeHost => {
            organizer
                && matches!(numeric(active, 22), Ok(value) if value != Some(1))
                && match numeric(active, 11) {
                    Ok(Some(0 | 1)) => true,
                    Ok(None) => leaf(current, 15).is_some_and(|saved| scalar(saved, 10) == Some(0)),
                    _ => false,
                }
        }
        Setting::AllowJoinRequests => {
            organizer
                && matches!(scalar(active, 12), Some(2 | 3))
                && matches!(scalar(active, 40), Some(1 | 2))
                && matches!(numeric(active, 49), Ok(None | Some(0 | 1)))
        }
    }
}

pub fn write_change(
    space: &str,
    change: Change,
    request: &str,
    mut write: impl FnMut(&[u8]),
) -> Result<(), Error> {
    if !space.strip_prefix("spaces/").is_some_and(space_id) {
        return Err(Error::InvalidIdentifier);
    }
    let (active, saved, active_mask, saved_mask) = match change {
        Change::Access(preset) => {
            let value = preset as u64;
            (
                Some(Number(12, value)),
                Some(Number(11, value)),
                "call_info.settings.access_type",
                "settings.access_type",
            )
        }
        Change::Setting(setting, enabled) => setting_fields(setting, enabled),
    };
    let active_row = [active.unwrap_or(Number(0, 0))];
    let active = if active.is_some() {
        active_row.as_slice()
    } else {
        &[]
    };
    let info = [Message(11, active)];
    let saved_row = [saved.unwrap_or(Number(0, 0))];
    let resource = [
        Bytes(1, space.as_bytes()),
        Message(6, &info),
        Message(15, &saved_row),
    ];
    let paths = [
        Bytes(1, active_mask.as_bytes()),
        Bytes(1, saved_mask.as_bytes()),
    ];
    let (resource, paths) = if saved.is_some() {
        (resource.as_slice(), paths.as_slice())
    } else {
        (
            resource.get(..2).ok_or(Error::Malformed)?,
            paths.get(..1).ok_or(Error::Malformed)?,
        )
    };
    emit(
        &[
            Message(1, resource),
            Message(2, paths),
            Bytes(3, request.as_bytes()),
        ],
        &mut write,
    );
    Ok(())
}

type SettingFields = (
    Option<super::Value<'static>>,
    Option<super::Value<'static>>,
    &'static str,
    &'static str,
);

fn setting_fields(setting: Setting, enabled: bool) -> SettingFields {
    let allowed = u64::from(enabled);
    let locked = u64::from(!enabled);
    match setting {
        Setting::Management => (
            Some(Number(7, allowed)),
            None,
            "call_info.settings.moderation_enabled",
            "",
        ),
        Setting::Reactions => (
            Some(Number(9, locked)),
            None,
            "call_info.settings.reactions_lock",
            "",
        ),
        Setting::ChatMessages => {
            let value = if enabled { 2 } else { 3 };
            (
                Some(Number(38, value)),
                Some(Number(36, value)),
                "call_info.settings.send_chat_lock",
                "settings.send_chat_lock",
            )
        }
        Setting::ScreenSharing => (
            Some(Number(3, locked)),
            Some(Number(4, locked)),
            "call_info.settings.present_lock",
            "settings.present_lock",
        ),
        Setting::Microphone => (
            Some(Number(5, locked)),
            None,
            "call_info.settings.audio_lock",
            "",
        ),
        Setting::Camera => (
            Some(Number(6, locked)),
            None,
            "call_info.settings.video_lock",
            "",
        ),
        Setting::AllowJoiningBeforeHost => (
            enabled.then_some(Number(11, 1)),
            Some(Number(10, allowed)),
            "call_info.settings.allow_joining_before_host",
            "settings.allow_joining_before_host",
        ),
        Setting::AllowJoinRequests => (
            Some(Number(40, allowed + 1)),
            Some(Number(38, allowed + 1)),
            "call_info.settings.knocking_setting",
            "settings.knocking_setting",
        ),
    }
}

pub fn can_manage(role: u64) -> bool {
    matches!(role, 1 | 5)
}

pub fn accepts_grant(current: Option<u64>, observed: u64, enabled: bool) -> bool {
    current.is_none_or(|current| observed > current || (observed == current && !enabled))
}

pub fn accepts_role(current: Option<(u64, u64)>, observed: u64, role: u64) -> bool {
    current.is_none_or(|(version, prior)| {
        observed > version
            || (observed == version && (!can_manage(role) || (prior == 1 && role == 5)))
    })
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Permissions {
    pub chat: bool,
    pub microphone: bool,
    pub camera: bool,
    pub screen: bool,
}

pub fn permissions(
    role: u64,
    chat: Option<bool>,
    legacy_lock: bool,
    microphone: Option<bool>,
    camera: Option<bool>,
    screen: Option<bool>,
) -> Permissions {
    let host = can_manage(role);
    Permissions {
        chat: if chat == Some(false) {
            host
        } else {
            !legacy_lock
        },
        microphone: host || microphone != Some(false),
        camera: host || camera != Some(false),
        screen: host || screen != Some(false),
    }
}

pub fn admission(role: u64, available: bool, management: bool) -> u8 {
    match role {
        1 => 1,
        5 if available && management => 2,
        _ => 0,
    }
}

pub fn can_admit(scope: u8, state: u64) -> bool {
    matches!(scope, 1 | 2) && (state == 3 || (scope == 1 && state == 13))
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum RouteUpdate {
    Keep,
    Replace,
    Clear,
}

pub fn route(current: Option<u64>, observed: u64, same: bool) -> RouteUpdate {
    match current {
        None => RouteUpdate::Replace,
        Some(version) if observed > version => RouteUpdate::Replace,
        Some(version) if observed == version && !same => RouteUpdate::Clear,
        Some(_) => RouteUpdate::Keep,
    }
}

pub struct SettingReadback {
    pub displayed: Option<bool>,
    pub active_chat: Option<bool>,
    pub saved_chat: Option<bool>,
    pub saved_screen: Option<bool>,
    pub saved_joining: Option<bool>,
    pub saved_requests: Option<bool>,
}

pub fn confirms_setting(setting: Setting, enabled: bool, state: SettingReadback) -> bool {
    let expected = Some(enabled);
    if state.displayed != expected {
        return false;
    }
    match setting {
        Setting::ChatMessages => state.active_chat == expected && state.saved_chat == expected,
        Setting::ScreenSharing => state.saved_screen == expected,
        Setting::AllowJoiningBeforeHost => state.saved_joining == expected,
        Setting::AllowJoinRequests => state.saved_requests == expected,
        _ => true,
    }
}
