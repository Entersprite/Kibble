use super::super::{
    conversation_id, directory::varints, labels::Requests, member_lookup,
    people::membership_request, profiles, proto, recovery::build_header, roster,
};
use super::valid_token;
use crate::{
    channel_http::CookieStore,
    pblite::{Fields, Value as Pblite},
    service_wire::{
        OperationFailure,
        host::{
            provider_failure,
            records::{equivalent, identity},
        },
    },
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec,
    vec::Vec,
};

const MAX_MEMBERS: usize = 1024;
const MAX_OWNER_PAGES: usize = 10;

pub(in crate::service_wire::host::provider::google) struct Group {
    pub response: Pblite<'static>,
    pub encoded_group: Vec<u8>,
    pub encoded_audiences: Vec<Vec<u8>>,
    pub state: u64,
}

impl Group {
    pub fn fields(&self) -> Fields<'_, '_> {
        Fields::new(&self.response)
            .nested(1)
            .expect("group address was verified")
    }

    pub fn group_message(
        &self,
        field: u32,
        name: &str,
    ) -> Result<DynamicMessage, OperationFailure> {
        let encoded = proto::repeated_parts(&self.encoded_group, field)
            .map_err(|_| decoding())?
            .concat();
        proto::decode(name, &encoded).map_err(|_| decoding())
    }

    pub fn description(&self) -> Option<&str> {
        self.fields()
            .nested(37)
            .map(|details| details.text(1).unwrap_or_default())
    }

    pub fn guidelines(&self) -> Option<&str> {
        self.fields()
            .nested(37)
            .map(|details| details.text(2).unwrap_or_default())
    }

    pub fn notification_bytes(&self) -> Result<Vec<u8>, OperationFailure> {
        let mut bytes = Vec::new();
        for state in proto::repeated_parts(&self.encoded_group, 12).map_err(|_| decoding())? {
            for payload in proto::repeated_parts(state, 12).map_err(|_| decoding())? {
                bytes.extend_from_slice(payload);
            }
        }
        Ok(bytes)
    }

    pub fn revision(&self) -> Option<String> {
        self.fields()
            .integer(13)
            .map(|revision| revision.to_string())
    }

    pub fn kind(&self) -> u64 {
        enum_value(&self.fields(), &self.encoded_group, 33, |kind| {
            matches!(kind, 0..=7 | 10)
        })
    }
}

pub(super) fn unknown_notification_level(settings: &[u8]) -> Option<u64> {
    varints(settings, 2).filter(|&value| value > 5).last()
}

#[derive(Default)]
pub(in crate::service_wire::host::provider::google) struct Permissions {
    legacy: BTreeSet<i64>,
    explicit: Vec<u8>,
}

impl Permissions {
    pub fn legacy(&self, permission: i64) -> bool {
        self.legacy.contains(&permission)
    }

    pub fn explicit(&self, permission: u64) -> Option<bool> {
        varints(&self.explicit, permission)
            .last()
            .map(|bit| bit == 1)
    }

    pub fn grants(&self, permission: i64) -> bool {
        self.explicit(permission as u64)
            .unwrap_or_else(|| self.legacy(permission))
    }

    fn read(mut row: DynamicMessage) -> Self {
        fn insert(numbers: Option<Wire>, into: &mut BTreeSet<i64>) {
            if let Some(Wire::List(numbers)) = numbers {
                into.extend(numbers.into_iter().filter_map(|value| match value {
                    Wire::I32(number) => Some(i64::from(number)),
                    _ => None,
                }));
            }
        }
        let mut result = Self::default();
        insert(row.take_field_by_number(2), &mut result.legacy);
        if let Some(Wire::Message(mut permissions)) = row.take_field_by_number(3) {
            result.explicit = permissions.encode_to_vec();
            insert(permissions.take_field_by_number(1), &mut result.legacy);
        }
        result
    }
}

pub(super) struct Roster {
    pub members: Vec<Membership>,
    pub next: Option<String>,
}

pub(super) struct Membership {
    pub id: Option<String>,
    pub kind: u64,
    pub role: u64,
    pub state: u64,
    pub group_addressed: bool,
}

impl Membership {
    pub fn human(&self) -> bool {
        self.kind == 0 && self.id.is_some()
    }

    pub fn is(&self, member: &str) -> bool {
        self.id.as_deref().is_some_and(|id| equivalent(id, member))
    }

    pub fn joined_owner(&self) -> bool {
        self.state == 2 && self.role == 4 && self.human()
    }

    fn read(
        fields: Fields<'_, '_>,
        raw: &[u8],
        conversation: &str,
    ) -> Result<Self, OperationFailure> {
        let address = fields.nested(1).ok_or_else(decoding)?;
        let group = address.nested(3);
        let group_addressed = group.is_some();
        if let Some(group) = group {
            if !conversation_id(&group).is_some_and(|id| equivalent(&id, conversation)) {
                return Err(decoding());
            }
        } else if !address
            .nested(2)
            .and_then(|space| space.text(1))
            .is_some_and(|id| {
                conversation
                    .strip_prefix("space/")
                    .is_some_and(|space| equivalent(id, space))
            })
        {
            return Err(decoding());
        }
        let user = address.nested(1).and_then(|member| member.nested(1));
        let raw_address = parts(raw, 1)?.concat();
        let raw_member = parts(&raw_address, 1)?.concat();
        let raw_user = parts(&raw_member, 1)?.concat();
        Ok(Self {
            id: user
                .as_ref()
                .and_then(|user| user.text(1))
                .filter(|id| !id.is_empty() && id.len() <= 1024)
                .map(String::from),
            kind: user
                .as_ref()
                .map_or(0, |user| enum_value(user, &raw_user, 2, |n| n <= 1)),
            role: enum_value(&fields, raw, 5, |n| n <= 6),
            state: enum_value(&fields, raw, 3, |n| matches!(n, 0..=4 | 6)),
            group_addressed,
        })
    }
}

#[derive(Default)]
pub(super) struct Profiles {
    pub members: BTreeMap<String, Profile>,
    pub organization: Option<String>,
}

pub(super) struct Profile {
    pub member: Value,
    pub customer: Option<String>,
    pub consumer: bool,
    pub blocked: Option<bool>,
}

impl<C: CookieStore> Requests<'_, '_, C> {
    pub async fn group_details(
        &mut self,
        group: &DynamicMessage,
        conversation: &str,
    ) -> Result<Option<Group>, OperationFailure> {
        let (message, raw) = self
            .call_bytes(
                "get_group",
                "GetGroupResponse",
                proto::build(
                    "GetGroupRequest",
                    [
                        (1, Wire::Message(group.clone())),
                        (
                            4,
                            Wire::List(
                                [0, 1, 5, 7, 8, 9]
                                    .into_iter()
                                    .map(Wire::EnumNumber)
                                    .collect(),
                            ),
                        ),
                        (5, Wire::Bool(true)),
                        (100, Wire::Message(build_header())),
                    ],
                )
                .encode_to_vec(),
                false,
            )
            .await?;
        let response = proto::fields(message).map_err(|_| decoding())?;
        let fields = Fields::new(&response);
        let address = fields
            .nested(1)
            .and_then(|group| group.nested(1))
            .and_then(|id| conversation_id(&id));
        if !address.is_some_and(|id| equivalent(&id, conversation)) {
            return Ok(None);
        }
        let state = enum_value(&fields, &raw, 6, |n| matches!(n, 0..=4 | 6));
        let encoded_group = proto::repeated_parts(&raw, 1)
            .map_err(|_| decoding())?
            .concat();
        Ok(Some(Group {
            response,
            encoded_group,
            encoded_audiences: proto::repeated_parts(&raw, 13)
                .map_err(|_| decoding())?
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect(),
            state,
        }))
    }

    pub async fn scoped_permissions(
        &mut self,
        group: &DynamicMessage,
        self_id: &str,
    ) -> Result<Permissions, OperationFailure> {
        let user = proto::build("UserId", [(1, Wire::String(self_id.into()))]);
        let member = proto::build("MemberId", [(1, Wire::Message(user))]);
        let address = proto::build(
            "MembershipId",
            [
                (1, Wire::Message(member)),
                (3, Wire::Message(group.clone())),
            ],
        );
        let mut response = self
            .call(
                "get_group_scoped_capabilities",
                "GetGroupScopedCapabilitiesResponse",
                proto::build(
                    "GetGroupScopedCapabilitiesRequest",
                    [
                        (1, Wire::List(vec![Wire::Message(address.clone())])),
                        (100, Wire::Message(build_header())),
                    ],
                ),
                false,
            )
            .await?;
        let Some(Wire::List(rows)) = response.take_field_by_number(1) else {
            return Ok(Permissions::default());
        };
        let mut matched = None;
        for row in rows {
            let Wire::Message(mut row) = row else {
                return Err(decoding());
            };
            if row.take_field_by_number(1) != Some(Wire::Message(address.clone())) {
                continue;
            }
            if matched.is_some() {
                return Err(decoding());
            }
            matched = Some(Permissions::read(row));
        }
        Ok(matched.unwrap_or_default())
    }

    pub(super) async fn participant_page(
        &mut self,
        group: &DynamicMessage,
        conversation: &str,
        token: Option<&str>,
    ) -> Result<Roster, OperationFailure> {
        self.roster_page(group, conversation, token, 1).await
    }

    pub(super) async fn roster_page(
        &mut self,
        group: &DynamicMessage,
        conversation: &str,
        token: Option<&str>,
        filter: i32,
    ) -> Result<Roster, OperationFailure> {
        let (reply, raw) = self
            .call_bytes(
                "list_members",
                "ListMembersResponse",
                roster::list_request_for(group, token, filter),
                true,
            )
            .await?;
        let reply = proto::fields(reply).map_err(|_| decoding())?;
        let reply = Fields::new(&reply);
        let next = reply.text(3).filter(|value| !value.is_empty());
        if next.is_some_and(|value| !valid_token(value) || Some(value) == token) {
            return Err(decoding());
        }
        let members = memberships(&reply, &raw, 1, conversation)?;
        let mut seen = BTreeSet::new();
        if filter == 1
            && members
                .iter()
                .filter(|member| member.human())
                .filter_map(|member| member.id.as_deref())
                .any(|id| !seen.insert(identity(id)))
        {
            return Err(decoding());
        }
        Ok(Roster {
            members,
            next: next.map(String::from),
        })
    }

    pub(super) async fn profiles<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a str>,
        viewer: Option<&'a str>,
    ) -> Result<Profiles, OperationFailure> {
        let wanted: BTreeMap<_, _> = ids
            .into_iter()
            .chain(viewer)
            .map(|id| (identity(id), id))
            .collect();
        let mut result = Profiles::default();
        let requested: Vec<_> = wanted.values().copied().collect();
        for ids in requested.chunks(profiles::BATCH) {
            let (reply, _) = self
                .call_bytes(
                    "get_members",
                    "GetMembersResponse",
                    member_lookup(ids.iter().copied()),
                    true,
                )
                .await?;
            let reply = proto::fields(reply).map_err(|_| decoding())?;
            let fields = Fields::new(&reply);
            for row in fields.repeated(1) {
                let Some(user) = row.nested(1) else {
                    continue;
                };
                let Some(mut member) = profiles::embedded_user(&user) else {
                    continue;
                };
                let Some(id) = member["id"].as_str() else {
                    continue;
                };
                let key = identity(id);
                let Some(id) = wanted.get(&key).filter(|id| ids.contains(id)) else {
                    continue;
                };
                if viewer.is_some() && member["kind"] != "human" {
                    continue;
                }
                member["id"] = json!(id);
                let organization = user.nested(12);
                let customer = organization
                    .as_ref()
                    .and_then(|org| org.nested(2))
                    .and_then(|customer| customer.nested(1))
                    .and_then(|id| id.text(1))
                    .filter(|id| !id.is_empty())
                    .map(String::from);
                result.members.entry(key).or_insert(Profile {
                    member,
                    customer,
                    consumer: organization
                        .is_some_and(|organization| organization.nested(1).is_some()),
                    blocked: user
                        .nested(13)
                        .map(|block| block.boolean(1).unwrap_or(false)),
                });
            }
        }
        result.organization = viewer
            .and_then(|viewer| result.members.get(&identity(viewer)))
            .and_then(|profile| profile.customer.clone());
        Ok(result)
    }

    pub(super) async fn addressed_membership(
        &mut self,
        conversation: &str,
        viewer: &str,
    ) -> Result<Option<Membership>, OperationFailure> {
        let request = membership_request(conversation, viewer).ok_or_else(decoding)?;
        let (reply, raw) = self
            .call_bytes(
                "get_membership",
                "GetMembershipResponse",
                request.encode_to_vec(),
                true,
            )
            .await?;
        let reply = proto::fields(reply).map_err(|_| decoding())?;
        let mut addressed = memberships(&Fields::new(&reply), &raw, 2, conversation)?
            .into_iter()
            .filter(|member| member.is(viewer));
        let member = addressed.next();
        if addressed.next().is_some() {
            return Err(decoding());
        }
        Ok(member)
    }

    pub(super) async fn may_leave(
        &mut self,
        group: &DynamicMessage,
        conversation: &str,
        viewer: &str,
    ) -> Result<bool, OperationFailure> {
        let member = self.addressed_membership(conversation, viewer).await?;
        match member
            .filter(|member| member.state == 2 && member.human())
            .map(|member| member.role)
        {
            Some(3 | 6) => Ok(true),
            Some(4) => self.other_owner(group, conversation, viewer).await,
            _ => Ok(false),
        }
    }

    pub(super) async fn other_owner(
        &mut self,
        group: &DynamicMessage,
        conversation: &str,
        viewer: &str,
    ) -> Result<bool, OperationFailure> {
        let mut token = None;
        let mut seen = BTreeSet::new();
        let mut count = 0;
        for _ in 0..MAX_OWNER_PAGES {
            let page = self
                .participant_page(group, conversation, token.as_deref())
                .await?;
            count += page.members.len();
            if count > MAX_MEMBERS {
                return Err(decoding());
            }
            if page
                .members
                .iter()
                .any(|member| !member.is(viewer) && member.joined_owner())
            {
                return Ok(true);
            }
            let Some(next) = page.next else {
                return Ok(false);
            };
            if !seen.insert(next.clone()) {
                return Err(decoding());
            }
            token = Some(next);
        }
        Err(decoding())
    }
}

fn memberships(
    fields: &Fields<'_, '_>,
    raw: &[u8],
    field: u32,
    conversation: &str,
) -> Result<Vec<Membership>, OperationFailure> {
    let parts = parts(raw, field)?;
    let rows = fields.repeated(field as usize);
    if parts.len() != rows.len() || rows.len() > MAX_MEMBERS {
        return Err(decoding());
    }
    rows.into_iter()
        .zip(parts)
        .map(|(row, raw)| Membership::read(row, raw, conversation))
        .collect()
}

fn parts(raw: &[u8], field: u32) -> Result<Vec<&[u8]>, OperationFailure> {
    proto::repeated_parts(raw, field).map_err(|_| decoding())
}

pub(super) fn enum_value(
    fields: &Fields<'_, '_>,
    raw: &[u8],
    field: usize,
    known: impl Fn(u64) -> bool,
) -> u64 {
    varints(raw, field as u64)
        .filter(|&value| !known(value))
        .last()
        .unwrap_or_else(|| fields.integer(field).unwrap_or_default() as u64)
}

pub(super) fn decoding() -> OperationFailure {
    let mut result = provider_failure();
    result.details =
        Some(json!({"type":"decoding","message":"The conversation response could not be read."}));
    result
}
