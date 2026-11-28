use super::proto;
use crate::{pblite::Fields, service_wire::encode_deadline};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use std::string::String;

#[cfg(feature = "service-runtime")]
mod commands;
#[cfg(feature = "service-runtime")]
mod state;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) use commands::OwnMutation;
#[cfg(feature = "service-runtime")]
pub(super) use state::Revision;
#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) use state::{OwnState, Part};

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(in crate::service_wire::host) enum Availability {
    #[default]
    Automatic,
    Away,
    DoNotDisturb(DateTime<Utc>),
}

impl Availability {
    #[cfg(feature = "service-runtime")]
    pub(super) fn permits_activity(self, now: DateTime<Utc>) -> bool {
        match self {
            Self::Automatic => true,
            Self::Away => false,
            Self::DoNotDisturb(until) => until <= now,
        }
    }

    pub(super) fn event(self) -> Option<Value> {
        let setting = match self {
            Self::Automatic => json!({"type":"automatic"}),
            Self::Away => json!({"type":"away"}),
            Self::DoNotDisturb(until) => {
                json!({"type":"doNotDisturb","until":encode_deadline(until).ok()?})
            }
        };
        Some(json!({"type":"availabilityChanged","availability":setting}))
    }

    #[cfg(feature = "service-runtime")]
    fn answering(self, status: &Fields<'_, '_>, now: DateTime<Utc>) -> Self {
        let Some((dnd, shared)) = status.nested(2).zip(status.boolean(5)) else {
            return self;
        };
        match dnd.integer(1) {
            Some(2) => match dnd_expiry(&dnd, now).filter(|until| *until > now) {
                Some(until) => Self::DoNotDisturb(until),
                None if shared => Self::Automatic,
                None => Self::Away,
            },
            Some(_) if shared => Self::Automatic,
            Some(_) => Self::Away,
            None => self,
        }
    }
}

pub(super) struct OwnStatus {
    pub member: String,
    pub availability: Option<Availability>,
    pub complete: bool,
    #[cfg(feature = "service-runtime")]
    pub availability_revision: Option<Revision>,
}

impl OwnStatus {
    pub fn decode(body: &[u8], now: DateTime<Utc>) -> Option<Self> {
        let response =
            proto::fields(proto::decode("GetSelfUserStatusResponse", body).ok()?).ok()?;
        let status = Fields::new(&response).nested(1)?;
        let user = status.nested(1)?;
        let member = user.text(1).filter(|id| !id.is_empty())?.into();
        let shared = status.boolean(5);
        let dnd = status.nested(2);
        let state = dnd.as_ref().and_then(|fields| fields.integer(1));
        let expiry = dnd
            .filter(|_| state == Some(2))
            .and_then(|fields| dnd_expiry(&fields, now));
        let availability = match (expiry.filter(|until| *until > now), shared, state) {
            (Some(until), _, _) => Some(Availability::DoNotDisturb(until)),
            (_, Some(false), _) => Some(Availability::Away),
            (_, Some(true), _) | (_, None, Some(1)) => Some(Availability::Automatic),
            _ => None,
        };
        Some(Self {
            member,
            availability,
            complete: shared.is_some() && (state == Some(1) || expiry.is_some()),
            #[cfg(feature = "service-runtime")]
            availability_revision: None,
        })
    }
}

pub(super) fn dnd_expiry(fields: &Fields<'_, '_>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if let Some(expiry) = fields.integer(2).filter(|value| *value > 0) {
        return DateTime::from_timestamp_micros(expiry);
    }
    let remaining = fields.integer(3).filter(|value| *value > 0)?;
    now.checked_add_signed(TimeDelta::microseconds(remaining))
}
