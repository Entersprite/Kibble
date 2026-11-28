use super::{append_text, bytes, field, number, scalar, text};
use crate::meet_data::host_policy::{self, Change};
pub(crate) use crate::meet_data::host_policy::{Preset, Setting as HostSetting};
use serde::Deserialize;
use std::{
    string::{String, ToString},
    vec::Vec,
};
use uuid::Uuid;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Artifact {
    Recording,
    Transcription,
    Notes,
}

impl Artifact {
    fn fields(self) -> (u64, &'static str) {
        match self {
            Self::Recording => (20, "recording_session_info"),
            Self::Transcription => (17, "transcription_session_info"),
            Self::Notes => (29, "smart_notes_session_info"),
        }
    }
}

pub(super) fn artifact(
    space: &str,
    current: &[u8],
    kind: Artifact,
    start: bool,
    session: Option<&str>,
    request: Uuid,
    language: Option<&str>,
) -> Option<Vec<u8>> {
    let (tag, path) = kind.fields();
    let observation = field(field(current, 6).ok()??, tag).ok()?;
    let phase = match observation {
        Some(row) => scalar(field(row, 2).ok()??, 1).ok()??,
        None => 3,
    };
    let mut info = Vec::new();
    if start {
        if !matches!(phase, 3 | 4) || session.is_some() {
            return None;
        }
    } else {
        let name = session.filter(|name| !name.is_empty() && name.len() <= 512)?;
        if !matches!(phase, 1 | 2) || text(observation?, 1) != Ok(Some(name)) {
            return None;
        }
        append_text(&mut info, 1, name);
    }
    let mut state = Vec::new();
    number(&mut state, 1, if start { 1 } else { 3 });
    if let Some(language) = language {
        if kind != Artifact::Recording
            || !start
            || !(2..=63).contains(&language.len())
            || !language
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        let mut preference = Vec::new();
        append_text(&mut preference, 1, language);
        bytes(&mut state, 6, &preference);
    }
    bytes(&mut info, 2, &state);
    if language.is_some() {
        number(&mut info, 4, 1);
    }
    let mut call_info = Vec::new();
    bytes(&mut call_info, tag, &info);
    let mut mask = String::from("call_info.");
    mask.push_str(path);
    if !start {
        mask.push_str(".session_state_info.session_state");
    }
    Some(update_space(space, &call_info, &[&mask], request, None))
}

pub(super) fn attendance(space: &str, enabled: bool, request: Uuid) -> Vec<u8> {
    update_settings(
        space,
        Some((4, u64::from(enabled))),
        None,
        &["call_info.settings.attendance_report_enabled"],
        request,
    )
}

pub(super) fn host_setting(
    space: &str,
    current: &[u8],
    organizer: bool,
    setting: HostSetting,
    enabled: bool,
    request: Uuid,
) -> Option<Vec<u8>> {
    write_change(
        space,
        current,
        organizer,
        Change::Setting(setting, enabled),
        request,
    )
}

pub(super) fn access(
    space: &str,
    current: &[u8],
    preset: Preset,
    request: Uuid,
) -> Option<Vec<u8>> {
    write_change(space, current, true, Change::Access(preset), request)
}

fn write_change(
    space: &str,
    current: &[u8],
    organizer: bool,
    change: Change,
    request: Uuid,
) -> Option<Vec<u8>> {
    if !host_policy::allows_change(current, organizer, change) {
        return None;
    }
    let mut body = Vec::new();
    host_policy::write_change(
        space,
        change,
        &request.to_string().to_ascii_uppercase(),
        |bytes| {
            body.extend_from_slice(bytes);
        },
    )
    .ok()?;
    Some(body)
}

fn update_settings(
    space: &str,
    active: Option<(u64, u64)>,
    saved: Option<(u64, u64)>,
    mask: &[&str],
    request: Uuid,
) -> Vec<u8> {
    let mut settings = Vec::new();
    if let Some((tag, value)) = active {
        number(&mut settings, tag, value);
    }
    let mut call_info = Vec::new();
    bytes(&mut call_info, 11, &settings);
    let saved = saved.map(|(tag, value)| {
        let mut settings = Vec::new();
        number(&mut settings, tag, value);
        settings
    });
    update_space(space, &call_info, mask, request, saved.as_deref())
}

fn update_space(
    space: &str,
    call_info: &[u8],
    mask: &[&str],
    request: Uuid,
    saved: Option<&[u8]>,
) -> Vec<u8> {
    let mut resource = Vec::new();
    append_text(&mut resource, 1, space);
    bytes(&mut resource, 6, call_info);
    if let Some(saved) = saved {
        bytes(&mut resource, 15, saved);
    }
    let mut body = Vec::new();
    bytes(&mut body, 1, &resource);
    let mut paths = Vec::new();
    for path in mask {
        append_text(&mut paths, 1, path);
    }
    bytes(&mut body, 2, &paths);
    append_text(&mut body, 3, &request.to_string().to_ascii_uppercase());
    body
}
