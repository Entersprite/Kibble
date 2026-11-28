//! Validation and projection of the active call's portable controls and state.

use super::{Lease, Phase, call_sources, normalized_code, refusal, valid_reference};
use crate::{
    service::Failure,
    service_wire::{OperationFailure, Request},
    storage::Error,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{boxed::Box, collections::BTreeSet, format, string::String, vec::Vec};
use uuid::Uuid;

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(in crate::service_wire::host) enum Control {
    Hand {
        raised: bool,
    },
    Invite {
        #[serde(rename = "memberID")]
        member_id: String,
        #[serde(skip)]
        request: Uuid,
    },
    Activity {
        activity: Box<Activity>,
        #[serde(skip)]
        request: Uuid,
    },
}

impl Control {
    pub(super) fn parse(request: &Request) -> Result<Self, OperationFailure> {
        let payload = &request.payload;
        let invalid = || call_sources::failure("invalidRequest");
        Ok(match request.operation.as_str() {
            "controlCallInteraction" => Self::Hand {
                raised: payload["raised"].as_bool().ok_or_else(invalid)?,
            },
            "inviteCallParticipant" => Self::Invite {
                member_id: payload["memberID"]
                    .as_str()
                    .filter(|id| valid_reference(id))
                    .ok_or_else(invalid)?
                    .into(),
                request: call_sources::uuid(&payload["invitationID"])?,
            },
            "performCallActivity" => {
                let activity =
                    Activity::deserialize(&payload["activity"]).map_err(|_| invalid())?;
                if !activity.valid() {
                    return Err(invalid());
                }
                Self::Activity {
                    activity: Box::new(activity),
                    request: call_sources::uuid(&payload["requestID"])?,
                }
            }
            _ => return Err(refusal(Failure::UnsupportedOperation)),
        })
    }

    pub(super) fn admit(&self, lease: &mut Lease, command: Uuid) -> Result<(), OperationFailure> {
        if lease.stopping || lease.meeting().phase != Phase::Connected {
            return Err(refusal(Failure::NotAuthorized));
        }
        let supported = lease
            .view
            .borrow()
            .interaction
            .as_ref()
            .is_some_and(|state| match self {
                Self::Hand { .. } => state.can_raise_hand,
                Self::Invite { .. } => state.can_invite,
                Self::Activity { activity, .. } => state.supports(activity),
            });
        if !supported {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        if !lease.pending.is_empty() {
            return Err(call_sources::failure("deviceBusy"));
        }
        match self {
            Self::Hand { .. } => {}
            Self::Invite { member_id, request } => {
                let signaling = lease
                    .signaling
                    .as_mut()
                    .ok_or_else(|| refusal(Failure::NotAuthorized))?;
                consume(&mut lease.invitations, *request, 1024)?;
                signaling.grant_guest(command, member_id.clone());
            }
            Self::Activity { request, .. } => consume(&mut lease.activities, *request, 4096)?,
        }
        Ok(())
    }
}

fn consume(
    ids: &mut BTreeSet<Uuid>,
    request: Uuid,
    maximum: usize,
) -> Result<(), OperationFailure> {
    if ids.contains(&request) {
        return Err(call_sources::failure("operationConflict"));
    }
    if ids.len() == maximum {
        return Err(refusal(Failure::Overloaded));
    }
    ids.insert(request);
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::service_wire::host) struct Activity {
    action: String,
    #[serde(rename = "resourceID", skip_serializing_if = "Option::is_none")]
    resource_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selections: Option<Vec<i64>>,
    #[serde(rename = "participantIDs", skip_serializing_if = "Option::is_none")]
    participant_ids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording_caption_language: Option<String>,
}

impl Activity {
    fn valid(&self) -> bool {
        !self.action.is_empty()
            && bounded(&self.action, 64)
            && self.text.as_ref().is_none_or(|text| bounded(text, 16_000))
            && self.options.as_ref().is_none_or(|options| {
                options.len() <= 10 && options.iter().all(|choice| bounded(choice, 1000))
            })
            && self.selections.as_ref().is_none_or(|selections| {
                selections.len() <= 10 && selections.iter().all(|index| (0..10).contains(index))
            })
            && self.participant_ids.as_ref().is_none_or(|ids| {
                ids.len() <= 256 && ids.iter().collect::<BTreeSet<_>>().len() == ids.len()
            })
            && self
                .recording_caption_language
                .as_ref()
                .is_none_or(|language| bounded(language, 64))
    }
}

fn bounded(value: &str, maximum: usize) -> bool {
    value.len() <= maximum && !value.contains('\0')
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Participant {
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(rename = "parentID", skip_serializing_if = "Option::is_none")]
    parent_id: Option<Uuid>,
    #[serde(default)]
    is_presentation: bool,
    #[serde(default)]
    is_local: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    microphone_muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hand_raised: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hand_raised_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_speaking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    can_send_to_waiting_room: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    can_block_in_meeting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_pinned_for_everyone: Option<bool>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Role {
    Host,
    Cohost,
    Participant,
}

pub(super) fn roster_valid(participants: &[Participant]) -> bool {
    participants.len() <= 256
        && participants
            .iter()
            .map(|row| row.id)
            .collect::<BTreeSet<_>>()
            .len()
            == participants.len()
        && participants.iter().all(|row| {
            row.display_name
                .as_ref()
                .is_none_or(|name| bounded(name, 1024))
                && row
                    .hand_raised_at
                    .as_ref()
                    .is_none_or(|date| bounded(date, 64))
        })
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    #[serde(rename = "joinURL", skip_serializing_if = "Option::is_none")]
    join_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dial_in: Option<DialIn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alternate_dial_ins: Option<Vec<DialIn>>,
    #[serde(rename = "dialInNumbersURL", skip_serializing_if = "Option::is_none")]
    dial_in_numbers_url: Option<String>,
    #[serde(default)]
    can_raise_hand: bool,
    #[serde(default)]
    can_invite: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    activities: Option<Value>,
}

impl State {
    pub(super) fn validate(&self, expected_url: &str) -> Result<(), Error> {
        let code = self.join_url.as_deref().and_then(normalized_code);
        let url_valid = self.join_url.as_deref().is_none_or(|url| {
            url == expected_url
                && code
                    .is_some_and(|code| url.strip_prefix("https://meet.google.com/") == Some(code))
        }) && self.dial_in_numbers_url.as_ref().is_none_or(|url| {
            code.is_some_and(|code| *url == format!("https://tel.meet/{code}?hs=5"))
        });
        let dial_valid = self.dial_in.as_ref().is_none_or(DialIn::valid)
            && self
                .alternate_dial_ins
                .as_ref()
                .is_none_or(|rows| rows.len() <= 127 && rows.iter().all(DialIn::valid));
        let activity_valid = self.activities.as_ref().is_none_or(|activities| {
            activities.is_object()
                && ["availableActions", "recordingCaptionLanguages"]
                    .iter()
                    .all(|key| {
                        activities[key].is_null()
                            || activities[key].as_array().is_some_and(|values| {
                                values.len() <= 256
                                    && values.iter().all(|value| {
                                        value.as_str().is_some_and(|value| bounded(value, 64))
                                    })
                            })
                    })
                && serde_json::to_vec(activities).is_ok_and(|bytes| bytes.len() <= 2 * 1024 * 1024)
        });
        if url_valid && dial_valid && activity_valid {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }

    fn supports(&self, activity: &Activity) -> bool {
        self.activities.as_ref().is_some_and(|state| {
            includes(&state["availableActions"], &activity.action)
                && activity
                    .recording_caption_language
                    .as_ref()
                    .is_none_or(|language| {
                        activity.action == "recording"
                            && activity.enabled.unwrap_or(true)
                            && includes(&state["recordingCaptionLanguages"], language)
                    })
        })
    }
}

fn includes(value: &Value, text: &str) -> bool {
    value
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row.as_str() == Some(text)))
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DialIn {
    phone_number: String,
    pin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    region_code: Option<String>,
}

impl DialIn {
    fn valid(&self) -> bool {
        let phone = self.phone_number.strip_prefix('+');
        self.phone_number.len() <= 40
            && phone.is_some_and(|phone| {
                (7..=15).contains(&phone.bytes().filter(u8::is_ascii_digit).count())
                    && phone
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || b" -().".contains(&byte))
            })
            && (1..=16).contains(&self.pin.len())
            && self.pin.bytes().all(|byte| byte.is_ascii_digit())
            && self.region_code.as_ref().is_none_or(|region| {
                region.len() == 2 && region.bytes().all(|byte| byte.is_ascii_uppercase())
            })
    }
}
