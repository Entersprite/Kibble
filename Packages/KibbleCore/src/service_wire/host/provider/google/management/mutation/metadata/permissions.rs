use super::super::super::super::{proto, recovery::build_header};
use super::super::super::{mapping, wire::decoding};
use super::{Group, GroupView, invalid, not_authorized, provider_problem, unsupported};
use crate::service_wire::OperationFailure;
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec,
    vec::Vec,
};

const ROLES: [u32; 5] = [1, 2, 3, 5, 6];

#[derive(Clone, Copy, Eq, PartialEq)]
enum Access {
    Restricted,
    Discoverable,
    Open,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Audience {
    Owners,
    Managers,
    Members,
    Organization,
}

impl Audience {
    fn decode(token: &Value) -> Result<Self, OperationFailure> {
        match token["type"].as_str() {
            Some("owners") => Ok(Self::Owners),
            Some("managers") => Ok(Self::Managers),
            Some("members") => Ok(Self::Members),
            Some("organization") => Ok(Self::Organization),
            Some(_) => Err(unsupported()),
            None => Err(invalid()),
        }
    }

    fn token(self) -> &'static str {
        match self {
            Self::Owners => "owners",
            Self::Managers => "managers",
            Self::Members => "members",
            Self::Organization => "organization",
        }
    }
}

pub(in crate::service_wire::host::provider::google::management::mutation) struct Patch {
    access: Option<Access>,
    request: Option<bool>,
    permissions: BTreeMap<String, Audience>,
}

impl Patch {
    pub fn decode(value: &Value) -> Result<Self, OperationFailure> {
        if !value.is_object() {
            return Err(invalid());
        }
        let access = if value["access"].is_null() {
            None
        } else {
            Some(
                match value["access"]["type"].as_str().ok_or_else(invalid)? {
                    "restricted" => Access::Restricted,
                    "discoverable" => Access::Discoverable,
                    "open" => Access::Open,
                    _ => return Err(unsupported()),
                },
            )
        };
        let request = if value["requestToJoin"].is_null() {
            None
        } else {
            Some(value["requestToJoin"].as_bool().ok_or_else(invalid)?)
        };
        let mut permissions = BTreeMap::new();
        if !value["permissions"].is_null() {
            for (id, value) in value["permissions"].as_object().ok_or_else(invalid)? {
                if !mapping::POLICIES.iter().any(|policy| id == policy.0) {
                    return Err(unsupported());
                }
                permissions.insert(id.clone(), Audience::decode(value)?);
            }
        }
        if access.is_none() && request.is_none() && permissions.is_empty() {
            return Err(unsupported());
        }
        Ok(Self {
            access,
            request,
            permissions,
        })
    }

    pub fn request(
        &self,
        group: &DynamicMessage,
        fresh: &Group,
        before: &GroupView,
    ) -> Result<DynamicMessage, OperationFailure> {
        if before.conversation["kind"] != "space" {
            return Err(unsupported());
        }
        let (access, current) = mapping::settings(fresh, &before.caps, &mut BTreeSet::new());
        if (self.access.is_some() && current["canChangeAccess"] != true)
            || (self.request.is_some() && current["canChangeRequestToJoin"] != true)
        {
            return Err(not_authorized());
        }
        let effective_open = self
            .access
            .map_or(access == "open", |value| value == Access::Open);
        let effective_request = self
            .request
            .unwrap_or_else(|| current["requestToJoin"].as_bool().unwrap_or_default());
        if effective_open && effective_request {
            return Err(unsupported());
        }
        let grants = current["permissions"].as_array().ok_or_else(decoding)?;
        self.validate_visibility(grants)?;
        let organization = organization(fresh)?;
        let mut set = fresh.group_message(48, "SpacePermissionSet")?;
        let mut rules = take_messages(&mut set, 1);
        let original = rules.clone();
        for (id, audience) in &self.permissions {
            let granted = grants.iter().any(|grant| {
                grant["id"] == *id
                    && grant["isEditable"] == true
                    && grant["allowedAudiences"].as_array().is_some_and(|values| {
                        values.iter().any(|value| value["type"] == audience.token())
                    })
            });
            if !granted {
                return Err(not_authorized());
            }
            let number = mapping::POLICIES
                .iter()
                .find(|policy| policy.0 == id)
                .ok_or_else(unsupported)?
                .1;
            let rule = rule_mut(&mut rules, number as i32)?;
            let mut roles = submessage(rule, 2).ok_or_else(unsupported)?;
            for (field, enabled) in [
                (1, true),
                (2, *audience >= Audience::Members),
                (3, false),
                (6, *audience != Audience::Owners),
            ] {
                roles.set_field_by_number(field, Wire::Bool(enabled));
            }
            rule.set_field_by_number(2, Wire::Message(roles));
            if *audience == Audience::Organization {
                set_audience(rule, Some(organization.clone().ok_or_else(unsupported)?));
            } else {
                rule.clear_field_by_number(3);
            }
        }
        if let Some(access) = self.access {
            let org = organization.as_ref().ok_or_else(unsupported)?;
            for number in [24, 25] {
                let rule = rule_mut(&mut rules, number)?;
                let find = number == 24;
                let mut roles = submessage(rule, 2).ok_or_else(decoding)?;
                for (field, enabled) in [(1, find), (2, find), (3, true), (6, find)] {
                    roles.set_field_by_number(field, Wire::Bool(enabled));
                }
                rule.set_field_by_number(2, Wire::Message(roles));
                if (find && access != Access::Restricted) || (!find && access == Access::Open) {
                    set_audience(rule, Some(org.clone()));
                } else {
                    rule.clear_field_by_number(3);
                }
            }
        }
        if let Some(enabled) = self.request {
            let rule = rule_mut(&mut rules, 22)?;
            if !standard_request(rule, organization.as_ref()) {
                return Err(unsupported());
            }
            let mut roles = submessage(rule, 2).ok_or_else(decoding)?;
            for field in ROLES {
                roles.set_field_by_number(field, Wire::Bool(false));
            }
            rule.set_field_by_number(2, Wire::Message(roles));
            let predicate = enabled.then(|| {
                proto::build(
                    "SpacePermissionAudience",
                    [
                        (1, Wire::String(String::new())),
                        (
                            2,
                            Wire::Message(proto::build(
                                "SpaceAudienceId",
                                [(1, Wire::String(String::new()))],
                            )),
                        ),
                        (3, Wire::I32(0)),
                        (4, Wire::I32(1)),
                    ],
                )
            });
            set_audience(rule, predicate);
        }
        let mut changes: Vec<_> = rules
            .iter()
            .zip(&original)
            .filter(|(rule, original)| {
                *rule != *original && !(self.access.is_some() && matches!(number(rule), 24 | 25))
            })
            .map(|(rule, _)| Wire::Message(rule.clone()))
            .collect();
        if self.access.is_some() {
            for number in [25, 24] {
                changes.push(Wire::Message(rule_mut(&mut rules, number)?.clone()));
            }
        }
        if changes.is_empty() {
            return Err(unsupported());
        }
        let permissions = proto::build("SpacePermissionSet", [(1, Wire::List(changes))]);
        let mut header = build_header();
        let flags = proto::build(
            "ClientFeatureCapabilities",
            [10, 37, 56, 64, 70]
                .into_iter()
                .map(|field| (field, Wire::EnumNumber(2))),
        );
        header.set_field_by_number(5, Wire::Message(flags));
        Ok(proto::build(
            "UpdateGroupRequest",
            [
                (4, Wire::List(vec![Wire::EnumNumber(6)])),
                (8, Wire::Message(permissions)),
                (11, Wire::Message(group.clone())),
                (100, Wire::Message(header)),
            ],
        ))
    }

    fn validate_visibility(&self, grants: &[Value]) -> Result<(), OperationFailure> {
        if !self.permissions.contains_key("viewMembers")
            && !self.permissions.contains_key("manageMembers")
        {
            return Ok(());
        }
        let resolved = |id| {
            self.permissions.get(id).copied().or_else(|| {
                grants
                    .iter()
                    .find(|grant| grant["id"] == id)
                    .and_then(|grant| Audience::decode(&grant["audience"]).ok())
            })
        };
        if resolved("manageMembers")
            .zip(resolved("viewMembers"))
            .is_some_and(|(manage, view)| manage <= view)
        {
            Ok(())
        } else {
            Err(provider_problem(
                "People who manage members must be able to view them.",
            ))
        }
    }
}

pub(super) fn confirms(wanted: &DynamicMessage, current: &DynamicMessage) -> bool {
    let current = messages(current, 1);
    messages(wanted, 1).iter().all(|wanted| {
        let mut matched = current
            .iter()
            .filter(|actual| number(actual) == number(wanted));
        let Some(actual) = matched.next() else {
            return false;
        };
        matched.next().is_none()
            && ROLES
                .iter()
                .all(|&field| role(actual, field) == role(wanted, field))
            && audience_keys(actual) == audience_keys(wanted)
    })
}

fn organization(group: &Group) -> Result<Option<DynamicMessage>, OperationFailure> {
    let mut org = None;
    for raw in &group.encoded_audiences {
        let value = proto::decode("SpacePermissionAudience", raw).map_err(|_| decoding())?;
        if integer(&value, 4) == 1 && selected_id(&value).is_some() {
            if org.is_some() {
                return Ok(None);
            }
            org = Some(value);
        }
    }
    Ok(org)
}

fn rule_mut(
    rules: &mut [DynamicMessage],
    permission: i32,
) -> Result<&mut DynamicMessage, OperationFailure> {
    let mut matched = rules.iter_mut().filter(|rule| number(rule) == permission);
    let row = matched.next().ok_or_else(unsupported)?;
    if matched.next().is_some() {
        Err(unsupported())
    } else {
        Ok(row)
    }
}

fn set_audience(rule: &mut DynamicMessage, audience: Option<DynamicMessage>) {
    let values = audience.into_iter().map(Wire::Message).collect();
    let audiences = proto::build("SpacePermissionAudiences", [(1, Wire::List(values))]);
    rule.set_field_by_number(3, Wire::Message(audiences));
}

fn audiences(rule: &DynamicMessage) -> Vec<DynamicMessage> {
    submessage(rule, 3).map_or_else(Vec::new, |message| messages(&message, 1))
}

fn standard_request(rule: &DynamicMessage, organization: Option<&DynamicMessage>) -> bool {
    match audiences(rule).as_slice() {
        [] => true,
        [audience] => match selected_id(audience) {
            Some(id) => organization.and_then(selected_id).as_ref() == Some(&id),
            None => {
                integer(audience, 4) == 1
                    && audience.unknown_fields().next().is_none()
                    && submessage(audience, 2).is_none_or(|id| id.unknown_fields().next().is_none())
            }
        },
        _ => false,
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum AudienceKey {
    Selected(Vec<u8>),
    Predicate(i32, Vec<u8>, Vec<u8>),
}

fn audience_keys(rule: &DynamicMessage) -> BTreeSet<AudienceKey> {
    audiences(rule)
        .into_iter()
        .map(|mut audience| {
            if let Some(id) = selected_id(&audience) {
                return AudienceKey::Selected(id.encode_to_vec());
            }
            let kind = integer(&audience, 4);
            let mut id = submessage(&audience, 2).expect("audience has an ID field");
            id.clear_field_by_number(1);
            for field in 1..=4 {
                audience.clear_field_by_number(field);
            }
            AudienceKey::Predicate(kind, audience.encode_to_vec(), id.encode_to_vec())
        })
        .collect()
}

fn selected_id(audience: &DynamicMessage) -> Option<DynamicMessage> {
    let id = submessage(audience, 2)?;
    if matches!(id.get_field_by_number(1).as_deref(), Some(Wire::String(value)) if !value.is_empty())
    {
        Some(id)
    } else {
        None
    }
}

fn role(rule: &DynamicMessage, field: u32) -> bool {
    submessage(rule, 2)
        .is_some_and(|roles| roles.get_field_by_number(field).as_deref() == Some(&Wire::Bool(true)))
}

fn number(rule: &DynamicMessage) -> i32 {
    integer(rule, 1)
}

fn integer(message: &DynamicMessage, field: u32) -> i32 {
    match message.get_field_by_number(field).as_deref() {
        Some(Wire::I32(number)) => *number,
        _ => 0,
    }
}

fn submessage(message: &DynamicMessage, field: u32) -> Option<DynamicMessage> {
    match message.get_field_by_number(field)?.into_owned() {
        Wire::Message(message) => Some(message),
        _ => None,
    }
}

fn messages(message: &DynamicMessage, field: u32) -> Vec<DynamicMessage> {
    decode_messages(
        message
            .get_field_by_number(field)
            .map(|value| value.into_owned()),
    )
}

fn take_messages(message: &mut DynamicMessage, field: u32) -> Vec<DynamicMessage> {
    decode_messages(message.take_field_by_number(field))
}

fn decode_messages(values: Option<Wire>) -> Vec<DynamicMessage> {
    match values {
        Some(Wire::List(values)) => values
            .into_iter()
            .filter_map(|value| match value {
                Wire::Message(message) => Some(message),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}
