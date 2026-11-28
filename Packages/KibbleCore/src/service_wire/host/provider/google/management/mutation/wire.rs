use super::{
    super::{
        mapping,
        wire::{Group, decoding, enum_value},
    },
    Draft, DraftKind, Edit, Mutation, Own, Person,
};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service_wire::{
        OperationFailure,
        host::{
            records::{equivalent, identity},
            runtime::now,
        },
    },
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use super::super::super::{
    conversation_id,
    labels::{Requests, failure},
    proto,
    recovery::build_header,
};

enum Invite {
    Add,
    Join,
    Request,
}

impl Edit {
    pub(super) async fn dispatch(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        viewer: &str,
    ) -> Result<Vec<String>, OperationFailure> {
        match &self.mutation {
            Mutation::Metadata(_)
            | Mutation::Convert(_)
            | Mutation::Email(_)
            | Mutation::App { .. }
            | Mutation::Webhook(_) => Err(failure("unsupportedOperation")),
            Mutation::Add(ids) => requests.update_membership(self, ids, Invite::Add).await,
            Mutation::Own(Own::Join | Own::Accept | Own::RequestJoin) => {
                let invite = if matches!(self.mutation, Mutation::Own(Own::RequestJoin)) {
                    Invite::Request
                } else {
                    Invite::Join
                };
                requests
                    .update_membership(self, &[viewer.into()], invite)
                    .await
            }
            Mutation::Person {
                id,
                change: Person::Approve,
            } => {
                requests
                    .update_membership(self, &[id.clone()], Invite::Join)
                    .await
            }
            Mutation::Own(Own::Decline | Own::Leave) => {
                requests.remove_membership(self, viewer).await?;
                Ok(Vec::new())
            }
            Mutation::Person {
                id,
                change: Person::Remove | Person::Reject,
            } => {
                requests.remove_membership(self, id).await?;
                Ok(Vec::new())
            }
            Mutation::Own(Own::Block) => {
                requests.change_block(self, None, true, viewer).await?;
                Ok(Vec::new())
            }
            Mutation::Person {
                id,
                change: Person::Block(blocked),
            } => {
                requests
                    .change_block(self, Some(id), *blocked, viewer)
                    .await?;
                Ok(Vec::new())
            }
            Mutation::Person {
                id,
                change: Person::Role(role, _),
            } => {
                requests.update_role(self, id, *role).await?;
                Ok(Vec::new())
            }
            Mutation::Own(Own::Delete) => {
                requests
                    .call(
                        "delete_group_v2",
                        "DeleteGroupV2Response",
                        with_header(
                            "DeleteGroupV2Request",
                            [
                                (1, Wire::Message(self.group.clone())),
                                (2, Wire::Bool(true)),
                            ],
                        ),
                        true,
                    )
                    .await?;
                Ok(Vec::new())
            }
        }
    }
}

impl<C: CookieStore> Requests<'_, '_, C> {
    pub(super) async fn create_conversation(
        &mut self,
        draft: &Draft,
        viewer: &str,
    ) -> Result<Value, OperationFailure> {
        let invitees = draft
            .invites
            .iter()
            .map(|id| {
                let invitee = proto::build("InviteeInfo", [(1, Wire::Message(user_id(id)))]);
                Wire::Message(proto::build(
                    "InviteeMemberInfo",
                    [(1, Wire::Message(invitee))],
                ))
            })
            .collect();
        let details = proto::build(
            "GroupDetails",
            [(1, Wire::String(draft.description.clone()))],
        );
        let mut fields = vec![
            (8, Wire::List(invitees)),
            (12, Wire::Message(details)),
            (13, Wire::EnumNumber(draft.kind.provider_type())),
        ];
        if !draft.name.is_empty() {
            fields.push((1, Wire::String(draft.name.clone())));
        }
        let group = proto::build("SpaceCreationInfo", fields);
        let (message, raw) = self
            .call_bytes(
                "create_group",
                "CreateGroupResponse",
                with_header(
                    "CreateGroupRequest",
                    [
                        (1, Wire::Message(group)),
                        (
                            3,
                            Wire::String(uuid::Uuid::new_v4().to_string().to_ascii_uppercase()),
                        ),
                        (4, Wire::Bool(false)),
                    ],
                )
                .encode_to_vec(),
                false,
            )
            .await?;
        if message.unknown_fields().any(|field| field.number() == 5) {
            return Err(unconfirmed());
        }
        let response = proto::fields(message).map_err(|_| decoding())?;
        let fields = Fields::new(&response);
        let group = fields.nested(1).ok_or_else(unconfirmed)?;
        let id = group
            .nested(1)
            .and_then(|group| conversation_id(&group))
            .filter(|id| id.len() <= 1024)
            .ok_or_else(unconfirmed)?;
        let encoded_group = proto::repeated_parts(&raw, 1)
            .map_err(|_| decoding())?
            .concat();
        let kind = enum_value(&group, &encoded_group, 33, |number| {
            matches!(number, 0..=7 | 10)
        });
        let confirmed = match draft.kind {
            DraftKind::Space => id.starts_with("space/") && matches!(kind, 0 | 4 | 5 | 7),
            DraftKind::Group => matches!(kind, 0 | 3),
        };
        if !confirmed {
            return Err(unconfirmed());
        }
        let accepted = accepted_members(&fields.repeated(4), &id);
        let row = Group {
            response,
            encoded_group,
            encoded_audiences: Vec::new(),
            state: 2,
        };
        let mut conversation = mapping::conversation(&row, &id, None, now());
        conversation["kind"] = json!(draft.kind.token());
        conversation["members"] = json!(
            std::iter::once(viewer)
                .chain(
                    draft
                        .invites
                        .iter()
                        .filter(|id| accepted.contains(&identity(id)))
                        .map(String::as_str),
                )
                .collect::<Vec<_>>()
        );
        let failed = failed_members(&accepted, &draft.invites);
        Ok(json!({"conversation":conversation,"failedMembers":failed}))
    }

    async fn update_membership(
        &mut self,
        edit: &Edit,
        ids: &[String],
        mode: Invite,
    ) -> Result<Vec<String>, OperationFailure> {
        let mut fields = vec![
            (
                2,
                Wire::List(ids.iter().map(|id| Wire::Message(member_id(id))).collect()),
            ),
            (4, Wire::Message(edit.group.clone())),
        ];
        match mode {
            Invite::Join => fields.push((3, Wire::EnumNumber(2))),
            Invite::Request => fields.push((9, Wire::Bool(true))),
            Invite::Add => {}
        }
        let response = self
            .call(
                "create_membership",
                "CreateMembershipResponse",
                with_header("CreateMembershipRequest", fields),
                false,
            )
            .await?;
        let response = proto::fields(response).map_err(|_| decoding())?;
        let rows = Fields::new(&response).repeated(2);
        if rows.is_empty() {
            return Err(unconfirmed());
        }
        let accepted = accepted_members(&rows, &edit.id);
        Ok(failed_members(&accepted, ids))
    }

    async fn remove_membership(
        &mut self,
        edit: &Edit,
        member: &str,
    ) -> Result<(), OperationFailure> {
        let response = self
            .call(
                "remove_memberships",
                "RemoveMembershipsResponse",
                with_header(
                    "RemoveMembershipsRequest",
                    [
                        (1, Wire::List(vec![Wire::Message(member_id(member))])),
                        (2, Wire::Message(edit.group.clone())),
                    ],
                ),
                false,
            )
            .await?;
        let response = proto::fields(response).map_err(|_| decoding())?;
        let rows = Fields::new(&response).repeated(1);
        let mut matching = rows.iter().filter(|row| {
            row.nested(1)
                .and_then(|member| member.nested(1))
                .and_then(|user| user.text(1))
                .is_some_and(|id| equivalent(id, member))
        });
        if let Some(row) = matching.next() {
            if matching.next().is_none() && row.integer(2).unwrap_or_default() == 0 {
                return Ok(());
            }
        }
        Err(unconfirmed())
    }

    async fn update_role(
        &mut self,
        edit: &Edit,
        member: &str,
        role: i32,
    ) -> Result<(), OperationFailure> {
        let change = proto::build(
            "UpdateMembershipRoleRequest.Change",
            [
                (2, Wire::EnumNumber(role)),
                (3, Wire::Message(user_id(member))),
                (4, Wire::Message(edit.group.clone())),
            ],
        );
        let answer = self
            .call(
                "update_membership_role",
                "UpdateMembershipRoleResponse",
                with_header(
                    "UpdateMembershipRoleRequest",
                    [(1, Wire::List(vec![Wire::Message(change)]))],
                ),
                true,
            )
            .await?;
        let answer = proto::fields(answer).map_err(|_| decoding())?;
        let rows = Fields::new(&answer).repeated(1);
        let echo = rows
            .iter()
            .filter_map(|row| {
                let membership = row.nested(1)?;
                let id = addressed_member(&membership, &edit.id)?;
                equivalent(id, member)
                    .then(|| (membership.integer(5), row.integer(2).unwrap_or_default()))
            })
            .collect::<Vec<_>>();
        let expected = i64::from(role);
        if echo.as_slice() == [(Some(expected), 0)] {
            return Ok(());
        }
        if self
            .addressed_membership(&edit.id, member)
            .await?
            .is_some_and(|row| row.human() && row.state == 2 && row.role == u64::from(role as u32))
        {
            Ok(())
        } else {
            Err(unconfirmed())
        }
    }

    async fn change_block(
        &mut self,
        edit: &Edit,
        member: Option<&str>,
        blocked: bool,
        viewer: &str,
    ) -> Result<(), OperationFailure> {
        let entity = member.map_or_else(|| (2, edit.group.clone()), |member| (1, user_id(member)));
        let response = self
            .call(
                "block_entity",
                "BlockEntityResponse",
                with_header(
                    "BlockEntityRequest",
                    [
                        (entity.0, Wire::Message(entity.1)),
                        (3, Wire::Bool(blocked)),
                        (4, Wire::Bool(false)),
                    ],
                ),
                false,
            )
            .await?;
        let response = proto::fields(response).map_err(|_| decoding())?;
        let fields = Fields::new(&response);
        let state = fields.nested(1);
        if member.is_none()
            && state.as_ref().is_some_and(|state| {
                state.boolean(15).is_some_and(|actual| actual != blocked)
                    || state.nested(1).is_some_and(|id| {
                        id.nested(2)
                            .and_then(|group| conversation_id(&group))
                            .is_some_and(|id| !equivalent(&id, &edit.id))
                            || id
                                .nested(1)
                                .and_then(|user| user.text(1))
                                .is_some_and(|id| !equivalent(id, viewer))
                    })
            })
        {
            return Err(unconfirmed());
        }
        if state.is_none() && fields.nested(2).is_none() {
            return Err(unconfirmed());
        }
        Ok(())
    }
}

fn accepted_members(rows: &[Fields<'_, '_>], conversation: &str) -> BTreeSet<String> {
    let mut accepted = BTreeSet::new();
    let mut addressed = BTreeSet::new();
    for row in rows {
        let Some(id) = row
            .nested(1)
            .and_then(|member| addressed_member(&member, conversation))
        else {
            continue;
        };
        let key = identity(id);
        if addressed.insert(key.clone()) && row.integer(2).unwrap_or_default() == 0 {
            accepted.insert(key);
        } else {
            accepted.remove(&key);
        }
    }
    accepted
}

fn addressed_member<'a>(fields: &Fields<'a, '_>, conversation: &str) -> Option<&'a str> {
    let id = fields.nested(1)?;
    let returned = id.nested(3).and_then(|group| conversation_id(&group))?;
    if !equivalent(&returned, conversation) {
        return None;
    }
    id.nested(1)?.nested(1)?.text(1).filter(|id| !id.is_empty())
}

fn failed_members(accepted: &BTreeSet<String>, ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| !accepted.contains(&identity(id)))
        .cloned()
        .collect()
}

pub(super) fn with_header(
    name: &str,
    fields: impl IntoIterator<Item = (u32, Wire)>,
) -> DynamicMessage {
    proto::build(
        name,
        fields
            .into_iter()
            .chain([(100, Wire::Message(build_header()))]),
    )
}

pub(super) fn user_id(id: &str) -> DynamicMessage {
    proto::build("UserId", [(1, Wire::String(id.into()))])
}

fn member_id(id: &str) -> DynamicMessage {
    proto::build("MemberId", [(1, Wire::Message(user_id(id)))])
}

fn unconfirmed() -> OperationFailure {
    failure("operationUnknown")
}
