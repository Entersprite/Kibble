use super::super::{
    conversation_id,
    labels::{Requests, failure},
    profiles, proto,
    recovery::build_header,
    web_url::https_avatar,
};
use super::{GroupView, Page, invalid, web, wire::decoding};
use crate::{
    channel_http::CookieStore,
    pblite::{Fields, Value as Pb},
    service::Failure,
    service_wire::{
        OperationFailure,
        host::{
            records::{equivalent, identity},
            refusal,
        },
    },
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec,
    vec::Vec,
};

pub(super) const ADD: &str = "addApp";
pub(super) const REMOVE: &str = "removeApp";

pub(super) fn app_id(value: &Value) -> Result<&str, OperationFailure> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 256)
        .ok_or_else(invalid)
}

pub(super) async fn add_installed(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
    view: &GroupView,
    page: &mut Page,
) -> Result<(), OperationFailure> {
    require_joined(view)?;
    let mut installed = Vec::new();
    for app in resolved(requests, group, id).await? {
        page.profiles.push(app.member.clone());
        let actions = if view.actions.contains(REMOVE) {
            &[REMOVE, "message"][..]
        } else {
            &["message"][..]
        };
        installed.push(app.value(actions));
    }
    page.value["apps"] = json!(installed);
    page.value["canAddApps"] = json!(view.actions.contains(ADD));
    Ok(())
}

pub(super) async fn search(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
    view: &GroupView,
    query: &str,
) -> Result<Page, OperationFailure> {
    require_joined(view)?;
    if !view.actions.contains(ADD) {
        return Err(unsupported());
    }
    let mut seen: BTreeSet<_> = installed_ids(requests, group, id)
        .await?
        .iter()
        .map(|id| identity(id))
        .collect();
    let answer = web::call(
        requests,
        "wxhTDd",
        json!([query, null, null, null, null, [1]]),
    )
    .await?;
    let bytes = serde_json::to_vec(&answer).map_err(|_| decoding())?;
    let answer = Pb::parse(&bytes).map_err(|_| decoding())?;
    let fields = Fields::new(&answer);
    if fields.values(1).any(|field| field.array().is_none()) {
        return Err(decoding());
    }
    let users = fields.repeated(1);
    if users.len() > 100 {
        return Err(decoding());
    }
    let mut matches = Vec::new();
    let mut profiles = Vec::new();
    for user in users {
        let Some(app) = user.nested(10).filter(|id| id.integer(3) == Some(1)) else {
            continue;
        };
        let Some(raw) = app
            .text(2)
            .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 256)
        else {
            continue;
        };
        if !seen.insert(identity(raw)) {
            continue;
        }
        let mut member = json!({"id":raw,"kind":"app"});
        for (field, key) in [(2, "displayName"), (4, "email")] {
            if let Some(value) = user.text(field).filter(|value| !value.is_empty()) {
                member[key] = json!(value);
            }
        }
        if let Some(url) = user.text(3).and_then(https_avatar) {
            member["avatarURL"] = json!(url);
        }
        profiles.push(member.clone());
        let description = user
            .nested(11)
            .and_then(|info| info.text(2))
            .map(String::from);
        matches.push(
            App {
                member,
                description,
            }
            .value(&[ADD]),
        );
    }
    Ok(Page {
        value: json!(matches),
        profiles,
    })
}

pub(super) struct App {
    pub member: Value,
    description: Option<String>,
}

impl App {
    fn value(self, actions: &[&str]) -> Value {
        json!({"member":self.member,"description":self.description,"allowedActions":actions})
    }
}

pub(super) async fn resolved(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
) -> Result<Vec<App>, OperationFailure> {
    let ids = installed_ids(requests, group, id).await?;
    let mut known = bot_profiles(requests, &ids).await?;
    Ok(ids
        .into_iter()
        .map(|id| {
            known.remove(&identity(&id)).unwrap_or_else(|| App {
                member: json!({"id":id,"kind":"app"}),
                description: None,
            })
        })
        .collect())
}

pub(super) async fn installed_ids(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    group: &DynamicMessage,
    id: &str,
) -> Result<Vec<String>, OperationFailure> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    let mut token = None;
    for _ in 0..10 {
        let result = requests.roster_page(group, id, token.as_deref(), 2).await?;
        for row in result.members {
            if !row.group_addressed {
                return Err(decoding());
            }
            if row.kind == 1 && matches!(row.state, 1 | 2) {
                if let Some(app) = row.id.filter(|app| seen.insert(identity(app))) {
                    ids.push(app);
                }
            }
        }
        if ids.len() > 512 {
            return Err(decoding());
        }
        let Some(next) = result.next else {
            return Ok(ids);
        };
        if !tokens.insert(next.clone()) {
            return Err(decoding());
        }
        token = Some(next);
    }
    Err(decoding())
}

async fn bot_profiles(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    ids: &[String],
) -> Result<BTreeMap<String, App>, OperationFailure> {
    let mut known = BTreeMap::new();
    for batch in ids.chunks(100) {
        let wanted: BTreeMap<_, _> = batch.iter().map(|id| (identity(id), id)).collect();
        let reply = requests
            .call(
                "get_members",
                "GetMembersResponse",
                with_header(
                    "GetMembersRequest",
                    [(
                        1,
                        Wire::List(
                            batch
                                .iter()
                                .map(|id| Wire::Message(bot_member(id)))
                                .collect(),
                        ),
                    )],
                ),
                true,
            )
            .await?;
        let fields = proto::fields(reply).map_err(|_| decoding())?;
        for row in Fields::new(&fields).repeated(1) {
            let Some(user) = row.nested(1) else {
                continue;
            };
            let Some(mut member) =
                profiles::embedded_user(&user).filter(|value| value["kind"] == "app")
            else {
                continue;
            };
            let Some(id) = member["id"].as_str() else {
                continue;
            };
            let key = identity(id);
            let Some(requested) = wanted.get(&key) else {
                continue;
            };
            member["id"] = json!(requested);
            let description = user
                .nested(9)
                .and_then(|info| info.text(2))
                .map(String::from);
            if known
                .insert(
                    key,
                    App {
                        member,
                        description,
                    },
                )
                .is_some()
            {
                return Err(decoding());
            }
        }
    }
    Ok(known)
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Add,
    Remove,
}

impl Change {
    pub fn action(self) -> &'static str {
        match self {
            Self::Add => ADD,
            Self::Remove => REMOVE,
        }
    }

    pub async fn prepare(
        self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        group: &DynamicMessage,
        id: &str,
        app: &String,
    ) -> Result<(), OperationFailure> {
        let eligible = match self {
            Self::Add => bot_profiles(requests, core::slice::from_ref(app))
                .await?
                .contains_key(&identity(app)),
            Self::Remove => installed_ids(requests, group, id)
                .await?
                .iter()
                .any(|row| equivalent(row, app)),
        };
        if eligible { Ok(()) } else { Err(unsupported()) }
    }

    pub async fn send(
        self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
        group: &DynamicMessage,
        id: &str,
        app: &str,
    ) -> Result<(), OperationFailure> {
        let bots = Wire::List(vec![Wire::Message(bot_member(app))]);
        let response = match self {
            Self::Add => {
                requests
                    .call(
                        "create_membership",
                        "CreateMembershipResponse",
                        with_header(
                            "CreateMembershipRequest",
                            [(2, bots), (4, Wire::Message(group.clone()))],
                        ),
                        false,
                    )
                    .await?
            }
            Self::Remove => {
                requests
                    .call(
                        "remove_memberships",
                        "RemoveMembershipsResponse",
                        with_header(
                            "RemoveMembershipsRequest",
                            [(1, bots), (2, Wire::Message(group.clone()))],
                        ),
                        false,
                    )
                    .await?
            }
        };
        let response = proto::fields(response).map_err(|_| decoding())?;
        let fields = Fields::new(&response);
        let rows = match self {
            Self::Add => fields.repeated(2),
            Self::Remove => fields.repeated(1),
        };
        let mut matched = rows.iter().filter(|row| match self {
            Self::Add => row.nested(1).is_some_and(|membership| {
                let Some(address) = membership.nested(1) else {
                    return false;
                };
                address
                    .nested(3)
                    .and_then(|returned| conversation_id(&returned))
                    .is_some_and(|returned| equivalent(&returned, id))
                    && address.nested(1).is_some_and(|member| is_bot(&member, app))
            }),
            Self::Remove => row.nested(1).is_some_and(|member| is_bot(&member, app)),
        });
        let confirmed = matched.next().is_some_and(|row| {
            row.integer(2).unwrap_or_default() == 0
                && (matches!(self, Self::Remove)
                    || row
                        .nested(1)
                        .is_some_and(|membership| matches!(membership.integer(3), Some(1 | 2))))
        }) && matched.next().is_none();
        if confirmed {
            Ok(())
        } else {
            Err(failure("operationUnknown"))
        }
    }
}

pub(super) fn bot_user(id: &str) -> DynamicMessage {
    proto::build(
        "UserId",
        [(1, Wire::String(id.into())), (2, Wire::EnumNumber(1))],
    )
}

fn bot_member(id: &str) -> DynamicMessage {
    proto::build("MemberId", [(1, Wire::Message(bot_user(id)))])
}

fn is_bot(member: &Fields<'_, '_>, target: &str) -> bool {
    member.nested(1).is_some_and(|user| {
        user.integer(2) == Some(1) && user.text(1).is_some_and(|id| equivalent(id, target))
    })
}

fn with_header(name: &str, fields: impl IntoIterator<Item = (u32, Wire)>) -> DynamicMessage {
    proto::build(
        name,
        fields
            .into_iter()
            .chain([(100, Wire::Message(build_header()))]),
    )
}

pub(super) fn require_joined(view: &GroupView) -> Result<(), OperationFailure> {
    if view.group.state == 2 {
        Ok(())
    } else {
        Err(unsupported())
    }
}

fn unsupported() -> OperationFailure {
    refusal(Failure::UnsupportedOperation)
}
