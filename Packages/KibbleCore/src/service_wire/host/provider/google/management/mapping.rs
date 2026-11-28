use super::super::{activity, micros, search::query_message, web_url::https_avatar};
use super::wire::{Group, Membership, Permissions, Profiles, unknown_notification_level};
use crate::{
    pblite::Fields,
    service_wire::host::records::{equivalent, identity},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{collections::BTreeSet, format, string::String, vec::Vec};

pub(super) fn membership(state: u64) -> Value {
    match state {
        1 => json!({"type":"invited"}),
        2 => json!({"type":"joined"}),
        6 => json!({"type":"requested"}),
        value => json!({"type":format!("provider:{value}")}),
    }
}

pub(super) fn conversation(
    details: &Group,
    id: &str,
    fallback: Option<Value>,
    now: DateTime<Utc>,
) -> Value {
    let group = details.fields();
    let kind = details.kind();
    let mut row = fallback.unwrap_or_else(|| {
        json!({
            "id":id, "kind":"provider", "members":[], "unreadCount":0,
            "isThreaded":false, "isMuted":false, "hasUnread":false,
        })
    });
    if row["kind"] == "provider" || row["kind"] == "groupDirectMessage" && matches!(kind, 4 | 5 | 7)
    {
        let kind = match kind {
            1 => "directMessage".into(),
            2 => "appDirectMessage".into(),
            3 => "groupDirectMessage".into(),
            4 | 5 | 7 => "space".into(),
            10 => "meetChat".into(),
            0 | 6 => "provider".into(),
            value => format!("attributeCheckerGroupType{value}"),
        };
        row["kind"] = json!(kind);
    }
    if let Some(name) = group.text(2) {
        row["title"] = json!(name);
    }
    if let Some(avatar) = group.text(28) {
        row["avatarURL"] = json!(https_avatar(avatar));
    }
    if let Some(sort) = group.integer(7).filter(|&time| time > 0).and_then(micros) {
        row["lastActivity"] = json!(sort);
    }
    if group.nested(27).is_some() {
        row["isThreaded"] = json!(true);
    }
    if row["kind"] != "meetChat" {
        row.as_object_mut()
            .expect("conversation object")
            .remove("meeting");
    }
    if let Some(values) = group
        .nested(12)
        .and_then(|read| read.nested(12))
        .and_then(|settings| activity::notification_values(&settings, now))
    {
        let unknown_level = details
            .notification_bytes()
            .ok()
            .and_then(|bytes| unknown_notification_level(&bytes))
            .map(activity::notification_level);
        if let Some(level) = unknown_level.or(values.level) {
            row["notificationLevel"] = json!(level);
        }
        if let Some(muted) = values.muted {
            row["isMuted"] = json!(muted);
            row["notificationMuteUntil"] = json!(values.expiry);
        }
    }
    if row["kind"] == "groupDirectMessage" {
        let members = Fields::new(&details.response).repeated(7);
        if !members.is_empty() {
            let ids: Vec<_> = members
                .iter()
                .filter_map(|member| member.nested(1)?.text(1))
                .filter(|id| !id.is_empty())
                .collect();
            row["memberCount"] = json!(ids.len());
            row["members"] = json!(ids);
        }
    }
    row
}

pub(super) fn details(
    group: &Group,
    conversation: Value,
    state: u64,
    actions: BTreeSet<&str>,
    access: &str,
    settings: Option<Value>,
) -> Value {
    let snippet = conversation["id"]
        .as_str()
        .and_then(|id| snippet(group, id));
    json!({
        "conversation":conversation,
        "description":group.description(),
        "guidelines":group.guidelines(),
        "revision":group.revision(),
        "membership":membership(state),
        "access":{"type":access},
        "settings":settings,
        "allowedActions":actions,
        "previewMessages":snippet.into_iter().collect::<Vec<_>>(),
        "fieldLimits":{"name":128,"description":150,"guidelines":5000},
    })
}

fn snippet(details: &Group, conversation: &str) -> Option<Value> {
    let fields = Fields::new(&details.response).nested(10)?;
    if fields.integer(8).is_some_and(|deleted| deleted != 0) {
        return None;
    }
    let message = query_message(fields).ok()??;
    if !message["conversationID"]
        .as_str()
        .is_some_and(|id| equivalent(id, conversation))
    {
        return None;
    }
    Some(message)
}

pub(super) fn conversation_actions(
    caps: &Permissions,
    kind: &str,
    state: u64,
) -> BTreeSet<&'static str> {
    let mut actions = BTreeSet::new();
    if state == 1 {
        actions.extend(["acceptInvitation", "declineInvitation"]);
        if kind == "space" {
            actions.insert("block");
        }
    }
    if state != 2 {
        return actions;
    }
    if caps.legacy(6) {
        actions.extend(["rename", "identity", "details"]);
    }
    if caps.legacy(8) {
        actions.extend(["description", "identity", "details"]);
        if kind == "space" {
            actions.insert("guidelines");
        }
    }
    for (grant, action) in [
        (14, "addPeople"),
        (21, super::apps::ADD),
        (33, super::apps::REMOVE),
        (30, "createWebhook"),
        (30, "editWebhook"),
        (35, "deleteWebhook"),
    ] {
        if caps.grants(grant) {
            actions.insert(action);
        }
    }
    if kind == "groupDirectMessage" && caps.grants(55) {
        actions.insert(super::conversion::ACTION);
    }
    if kind == "space" {
        if caps.explicit(3).unwrap_or_else(|| caps.legacy(2)) {
            actions.insert("deleteSpace");
        }
        for (number, action) in [(46, super::email::GENERATE), (48, super::email::DELIVERY)] {
            if caps.legacy(number) {
                actions.insert(action);
            }
        }
    }
    actions
}

pub(super) const POLICIES: [(&str, i64, u64); 8] = [
    ("viewMembers", 23, 67),
    ("manageMembers", 9, 25),
    ("modifyDetails", 3, 26),
    ("changeHistory", 1, 23),
    ("replyMessages", 5, 43),
    ("mentionAll", 2, 24),
    ("manageApps", 20, 41),
    ("manageWebhooks", 21, 42),
];

pub(super) fn settings(
    details: &Group,
    caps: &Permissions,
    actions: &mut BTreeSet<&'static str>,
) -> (&'static str, Value) {
    let response = Fields::new(&details.response);
    let group = details.fields();
    let organization = unique(response.repeated(13).into_iter().filter_map(|audience| {
        (audience.integer(4) == Some(1))
            .then(|| audience_id(&audience))
            .flatten()
    }));
    let rules = group
        .nested(48)
        .map(|set| set.repeated(1))
        .unwrap_or_default();
    let rule = |number| unique(rules.iter().filter(|rule| rule.integer(1) == Some(number)));
    let access = access(rule(24), rule(25), organization);
    let request = rule(22).map(audiences);
    let external = group.nested(20).and_then(|guest| match guest.integer(1) {
        Some(1) => Some(false),
        Some(2) => Some(true),
        _ => None,
    });
    let can_access = organization.is_some()
        && !matches!(access, "unknown" | "custom")
        && external != Some(true)
        && caps.explicit(68) == Some(true);
    let can_request = request
        .as_ref()
        .is_some_and(|audiences| standard_request(audiences, organization))
        && matches!(access, "restricted" | "discoverable")
        && caps.explicit(65) == Some(true);
    let mut editable = false;
    let mut permissions = Vec::new();
    for (id, number, grant) in POLICIES {
        let Some(rule) = rule(number) else {
            continue;
        };
        let audience = audience(rule, organization);
        let standard = !matches!(audience, "unknown" | "custom");
        let edit = standard && caps.explicit(grant) == Some(true);
        editable |= edit;
        let mut allowed = Vec::new();
        if standard {
            allowed.extend(["owners", "managers", "members"]);
            if id == "viewMembers" && organization.is_some() {
                allowed.push("organization");
            }
        }
        permissions.push(json!({
            "id":id, "audience":{"type":audience}, "isEditable":edit,
            "allowedAudiences":allowed.into_iter().map(|kind| json!({"type":kind})).collect::<Vec<_>>(),
        }));
    }
    if editable || can_access || can_request {
        actions.insert("settings");
    }
    if caps.legacy(3) {
        actions.extend(["emoji", "details"]);
    }
    let emoji = group
        .nested(30)
        .and_then(|avatar| avatar.nested(1))
        .and_then(|emoji| emoji.text(1));
    (
        access,
        json!({
            "permissions":permissions,
            "requestToJoin":request.map(|audiences| !audiences.is_empty()),
            "externalMembersAllowed":external, "emoji":emoji,
            "canChangeAccess":can_access, "canChangeRequestToJoin":can_request,
        }),
    )
}

fn unique<T>(mut candidates: impl Iterator<Item = T>) -> Option<T> {
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn audiences<'a, 'p>(rule: &Fields<'a, 'p>) -> Vec<Fields<'a, 'p>> {
    rule.nested(3)
        .map(|list| list.repeated(1))
        .unwrap_or_default()
}

fn audience_id<'p>(audience: &Fields<'p, '_>) -> Option<&'p str> {
    audience.nested(2)?.text(1).filter(|id| !id.is_empty())
}

fn access(
    find: Option<&Fields<'_, '_>>,
    join: Option<&Fields<'_, '_>>,
    organization: Option<&str>,
) -> &'static str {
    let (Some(find), Some(join)) = (find.map(audiences), join.map(audiences)) else {
        return "unknown";
    };
    if find.is_empty() && join.is_empty() {
        return "restricted";
    }
    let Some(org) = organization else {
        return "unknown";
    };
    let matches = |list: &[Fields<'_, '_>]| list.len() == 1 && audience_id(&list[0]) == Some(org);
    match (matches(&find), matches(&join), join.is_empty()) {
        (true, true, _) => "open",
        (true, false, true) => "discoverable",
        _ => "custom",
    }
}

fn audience(rule: &Fields<'_, '_>, organization: Option<&str>) -> &'static str {
    let Some(roles) = rule.nested(2) else {
        return "unknown";
    };
    let role = |number| roles.boolean(number).unwrap_or_default();
    if !role(1) {
        return "custom";
    }
    let audiences = audiences(rule);
    if !audiences.is_empty() {
        return if role(2)
            && role(6)
            && organization.is_some()
            && audiences.len() == 1
            && audiences[0].integer(4) == Some(1)
            && audience_id(&audiences[0]) == organization
        {
            "organization"
        } else {
            "custom"
        };
    }
    match (role(3), role(2), role(6)) {
        (true, _, _) | (false, true, false) => "custom",
        (false, true, true) => "members",
        (false, false, true) => "managers",
        (false, false, false) => "owners",
    }
}

fn standard_request(audiences: &[Fields<'_, '_>], organization: Option<&str>) -> bool {
    match audiences {
        [] => true,
        [audience] => audience_id(audience).map_or_else(
            || audience.integer(4) == Some(1),
            |id| organization == Some(id),
        ),
        _ => false,
    }
}

pub(super) fn participant(
    row: &Membership,
    profiles: &Profiles,
    viewer: &str,
    caps: &Permissions,
    owner: bool,
    self_role: bool,
) -> Value {
    let id = row.id.as_deref().expect("validated human roster member");
    let profile = profiles.members.get(&identity(id));
    let external = profile.and_then(|profile| {
        let org = profiles.organization.as_deref()?;
        if profile.consumer {
            Some(true)
        } else {
            profile.customer.as_deref().map(|customer| customer != org)
        }
    });
    let blocked = profile.and_then(|profile| profile.blocked);
    let member = profile.map_or_else(
        || json!({"kind":"human","id":id}),
        |profile| profile.member.clone(),
    );
    let other = !equivalent(viewer, id);
    let mut actions = BTreeSet::new();
    if other {
        if row.state == 6 {
            if caps.grants(14) {
                actions.insert("approveRequest");
            }
            if caps.grants(4) {
                actions.insert("rejectRequest");
            }
        }
        if matches!(row.state, 1 | 2) {
            if caps.grants(4) && (matches!(row.role, 3 | 6) || row.role == 4 && owner) {
                actions.insert("removePerson");
            }
            actions.insert(if blocked == Some(true) {
                "unblockPerson"
            } else {
                "blockPerson"
            });
        }
    }
    let mut roles = Vec::new();
    if (other || self_role) && row.state == 2 && matches!(row.role, 3 | 4 | 6) {
        if row.role == 3 && caps.grants(2) || row.role == 6 && caps.grants(60) {
            roles.extend(["member", "manager"]);
        }
        if owner && caps.grants(2) {
            if !roles.contains(&"member") {
                roles.push("member");
            }
            roles.push("owner");
            if caps.grants(60) && !roles.contains(&"manager") {
                roles.push("manager");
            }
        }
    }
    if !roles.is_empty() {
        actions.insert("setRole");
    }
    let role: String = match row.role {
        3 => "member".into(),
        4 => "owner".into(),
        6 => "manager".into(),
        role => format!("provider:{role}"),
    };
    json!({
        "member":member, "role":{"type":role}, "state":membership(row.state),
        "allowedRoles":roles.into_iter().map(|kind| json!({"type":kind})).collect::<Vec<_>>(),
        "allowedActions":actions, "isBlocked":blocked, "isExternal":external,
    })
}
