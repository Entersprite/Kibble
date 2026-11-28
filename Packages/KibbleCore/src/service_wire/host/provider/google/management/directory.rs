use super::super::{
    conversation_id, directory, labels::Requests, proto, recovery::build_header, writes::group_id,
};
use super::{
    ManagementRequest, encode_cursor, invalid, mapping, overloaded, preview::visible_snippets,
    valid_token, wire,
};
use crate::{
    channel_http::CookieStore,
    pblite::Fields,
    service_wire::{
        OperationFailure,
        host::{
            journal, projection,
            provider::{media, query::unchanged_since, seconds},
            provider_failure,
            records::identity,
            runtime::now,
        },
    },
};
use futures_util::{StreamExt, TryStreamExt, stream};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, string::String, vec, vec::Vec};

const PAGE_SIZE: usize = 50;
const DETAIL_CONCURRENCY: usize = 6;
const MAX_UNPRODUCTIVE_PAGES: usize = 16;
const MAX_DISCOVERED: usize = 4096;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Scope {
    All,
    Joined,
    Discover,
    Invitations,
    SpamInvitations,
}

impl Scope {
    fn matches(self, state: u64) -> bool {
        match self {
            Self::All => true,
            Self::Joined => state == 2,
            Self::Discover => state != 2,
            Self::Invitations | Self::SpamInvitations => state == 1,
        }
    }

    fn invites(self) -> bool {
        matches!(self, Self::Invitations | Self::SpamInvitations)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Organization {
    All,
    External,
    Internal,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Query {
    #[serde(default = "discover")]
    scope: Token<Scope>,
    text: String,
    #[serde(default = "all")]
    organization: Token<Organization>,
}

#[derive(Deserialize, Serialize)]
struct Token<T> {
    #[serde(rename = "type")]
    value: T,
}

fn discover() -> Token<Scope> {
    Token {
        value: Scope::Discover,
    }
}

fn all() -> Token<Organization> {
    Token {
        value: Organization::All,
    }
}

impl Query {
    pub fn decode(value: &Value) -> Result<Self, OperationFailure> {
        if !value.is_object() || serde_json::to_vec(value).map_err(|_| invalid())?.len() > 4096 {
            return Err(invalid());
        }
        serde_json::from_value(value.clone()).map_err(|_| invalid())
    }

    pub fn key(&self) -> Result<String, OperationFailure> {
        serde_json::to_string(self).map_err(|_| invalid())
    }

    pub fn check_token(&self, previous: Option<&str>) -> Result<(), OperationFailure> {
        if self.scope.value.invites() && previous.is_some() {
            Err(invalid())
        } else {
            Ok(())
        }
    }

    fn request(&self, token: Option<&str>) -> DynamicMessage {
        let criteria: &[(i32, i32)] = match self.scope.value {
            Scope::All => &[],
            Scope::Joined => &[(1, 0)],
            _ => &[(3, 2), (2, 0)],
        };
        let criteria = criteria
            .iter()
            .map(|&(kind, value)| {
                Wire::Message(proto::build(
                    "SearchSpaceDirectoryRequest.MembershipCriterion",
                    [(1, Wire::I32(kind)), (2, Wire::I32(value))],
                ))
            })
            .collect();
        let membership = proto::build(
            "SearchSpaceDirectoryRequest.MembershipFilter",
            [(1, Wire::List(criteria))],
        );
        let organization = match self.organization.value {
            Organization::All => 0,
            Organization::External => 1,
            Organization::Internal => 2,
        };
        let filter = proto::build(
            "SearchSpaceDirectoryRequest.Filter",
            [(1, Wire::Message(membership)), (2, Wire::I32(organization))],
        );
        let mut fields = vec![
            (1, Wire::I32(PAGE_SIZE as i32)),
            (4, Wire::I32(1)),
            (5, Wire::String(self.text.clone())),
            (6, Wire::String(String::new())),
            (8, Wire::Message(filter)),
            (9, Wire::Bool(false)),
            (100, Wire::Message(build_header())),
        ];
        if let Some(token) = token {
            fields.push((2, Wire::String(token.into())));
        }
        proto::build("SearchSpaceDirectoryRequest", fields)
    }
}

struct Summary {
    id: String,
    reported_state: Option<u64>,
    participants: Option<i64>,
    linked_groups: Option<i64>,
}

impl Summary {
    fn from_discovery(row: Fields<'_, '_>, raw: &[u8]) -> Option<Self> {
        let id = room(&row, 1)?;
        let counts = row
            .nested(10)
            .map(|counts| counts.repeated(1))
            .unwrap_or_default();
        let count = |kind| {
            counts
                .iter()
                .find(|count| count.integer(2) == Some(kind) && count.integer(3) == Some(2))
                .and_then(|count| count.integer(1))
                .filter(|&count| count >= 0)
        };
        Some(Self {
            id,
            reported_state: Some(wire::enum_value(&row, raw, 6, |n| matches!(n, 0..=4 | 6))),
            participants: count(1).or_else(|| row.integer(5).filter(|&count| count >= 0)),
            linked_groups: count(2),
        })
    }
}

struct Page {
    spaces: Vec<Value>,
    next: Option<String>,
}

impl ManagementRequest {
    pub(super) async fn directory(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore + Clone>,
        query: &Query,
        token: Option<&str>,
    ) -> Result<Value, OperationFailure> {
        for _ in 0..3 {
            let (baseline, known) = {
                let mut host = requests.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?
                    .database
                    .read(|storage| {
                        Ok((
                            journal::checkpoint(storage, &self.provider.account)?,
                            directory::table(projection::conversations(storage)?)?,
                        ))
                    })
                    .map_err(|_| provider_failure())?
            };
            let Page { mut spaces, next } = if query.scope.value.invites() {
                let summaries = invitations(requests, query).await?;
                Page {
                    spaces: detail_rows(requests, summaries, query.scope.value, &known).await?,
                    next: None,
                }
            } else {
                read_directory(requests, query, token, &known).await?
            };
            let next = next
                .as_deref()
                .map(|token| encode_cursor(&self.runtime, &query.key()?, token))
                .transpose()?;
            let mut host = requests.scope.host().map_err(|_| overloaded())?;
            let binding = self.binding(&mut host)?;
            let committed = binding
                .database
                .write(|storage| {
                    if !unchanged_since(storage, &baseline, affects_directory)? {
                        return Ok(false);
                    }
                    let at = seconds(now());
                    let mut messages = Vec::new();
                    for row in &mut spaces {
                        messages.extend_from_slice(visible_snippets(storage, row, at)?);
                    }
                    media::index_query_messages(storage, &json!({"messages":messages}), at)?;
                    Ok(true)
                })
                .map_err(|_| provider_failure())?;
            if committed {
                if let Some(runtime) = binding
                    .runtime
                    .as_mut()
                    .filter(|_| !query.scope.value.invites())
                {
                    runtime
                        .discovered_spaces
                        .extend(spaces.iter().filter_map(|row| {
                            let state = row["membership"]["type"].as_str()?;
                            if matches!(state, "joined" | "invited") {
                                return None;
                            }
                            row["conversation"]["id"].as_str().map(identity)
                        }));
                    while runtime.discovered_spaces.len() > MAX_DISCOVERED {
                        runtime.discovered_spaces.pop_first();
                    }
                }
                return Ok(json!({"spaces":spaces,"nextCursor":next}));
            }
        }
        Err(overloaded())
    }
}

async fn read_directory(
    requests: &mut Requests<'_, '_, impl CookieStore + Clone>,
    query: &Query,
    previous: Option<&str>,
    known: &directory::Rows,
) -> Result<Page, OperationFailure> {
    let mut seen = BTreeSet::new();
    let mut token = previous.map(String::from);
    for _ in 0..MAX_UNPRODUCTIVE_PAGES {
        if !seen.insert(token.clone()) {
            return Err(wire::decoding());
        }
        let (reply, raw) = requests
            .call_bytes(
                "search_space_directory",
                "SearchSpaceDirectoryResponse",
                query.request(token.as_deref()).encode_to_vec(),
                true,
            )
            .await?;
        let reply = proto::fields(reply).map_err(|_| wire::decoding())?;
        let reply = Fields::new(&reply);
        let raw_rows = proto::repeated_parts(&raw, 2).map_err(|_| wire::decoding())?;
        let rows = reply.repeated(2);
        if rows.len() != raw_rows.len() || rows.len() > PAGE_SIZE {
            return Err(wire::decoding());
        }
        let summaries = rows
            .into_iter()
            .zip(raw_rows)
            .filter_map(|(row, raw)| Summary::from_discovery(row, raw))
            .filter(|row| {
                row.reported_state
                    .is_some_and(|state| query.scope.value.matches(state))
            })
            .collect();
        let next = reply
            .text(1)
            .filter(|token| !token.is_empty())
            .map(String::from);
        if next.as_deref().is_some_and(|token| !valid_token(token))
            || next.is_some() && seen.contains(&next)
        {
            return Err(wire::decoding());
        }
        let spaces = detail_rows(requests, summaries, query.scope.value, known).await?;
        if !spaces.is_empty() || next.is_none() {
            return Ok(Page { spaces, next });
        }
        token = next;
    }
    Ok(Page {
        spaces: Vec::new(),
        next: token,
    })
}

async fn invitations(
    requests: &mut Requests<'_, '_, impl CookieStore>,
    query: &Query,
) -> Result<Vec<Summary>, OperationFailure> {
    let category = if matches!(query.scope.value, Scope::SpamInvitations) {
        2
    } else {
        1
    };
    let reply = requests
        .call(
            "list_invited_rooms",
            "ListInvitedRoomsResponse",
            proto::build(
                "ListInvitedRoomsRequest",
                [
                    (1, Wire::EnumNumber(category)),
                    (100, Wire::Message(build_header())),
                ],
            ),
            true,
        )
        .await?;
    let reply = proto::fields(reply).map_err(|_| wire::decoding())?;
    let rows = Fields::new(&reply).repeated(1);
    let term = identity(&query.text).to_lowercase();
    Ok(rows
        .into_iter()
        .filter(|row| {
            term.is_empty()
                || identity(row.text(1).unwrap_or_default())
                    .to_lowercase()
                    .contains(&term)
        })
        .filter_map(|row| {
            Some(Summary {
                id: room(&row, 2)?,
                reported_state: None,
                participants: None,
                linked_groups: None,
            })
        })
        .collect())
}

async fn detail_rows<C: CookieStore + Clone>(
    requests: &Requests<'_, '_, C>,
    rows: Vec<Summary>,
    scope: Scope,
    known: &directory::Rows,
) -> Result<Vec<Value>, OperationFailure> {
    let (provider, api, shutdown) = (requests.scope, requests.api, &requests.shutdown);
    let cookies = &*requests.cookies;
    stream::iter(rows.into_iter().map(|row| {
        let cached = known.get(&identity(&row.id));
        let mut cookies = cookies.clone();
        async move {
            if cached.is_some_and(|row| row["kind"] != "space") {
                return Ok(None);
            }
            let Some(group) = group_id(&row.id) else {
                return Ok(None);
            };
            let mut request = Requests {
                scope: provider,
                api,
                cookies: &mut cookies,
                shutdown: shutdown.clone(),
            };
            let details = request
                .group_details(&group, &row.id)
                .await?
                .ok_or_else(wire::decoding)?;
            let mut conversation = mapping::conversation(&details, &row.id, cached.cloned(), now());
            if conversation["kind"] != "space" {
                return Ok(None);
            }
            let state = match row.reported_state {
                Some(state) if !matches!(details.state, 2 | 6) && state != 2 => state,
                _ => details.state,
            };
            if !scope.matches(state) {
                return Ok(None);
            }
            let actions = match state {
                2 | 6 => BTreeSet::new(),
                1 if scope.invites() => {
                    BTreeSet::from(["acceptInvitation", "declineInvitation", "block"])
                }
                1 => BTreeSet::from(["acceptInvitation", "declineInvitation"]),
                _ => BTreeSet::from(["requestJoin"]),
            };
            if let Some(count) = row.participants {
                conversation["memberCount"] = json!(count);
            }
            let mut detail =
                mapping::details(&details, conversation, state, actions, "unknown", None);
            if let Some(count) = row.linked_groups {
                detail["linkedGroupCount"] = json!(count);
            }
            Ok(Some(detail))
        }
    }))
    .buffered(DETAIL_CONCURRENCY)
    .try_filter_map(|detail| async { Ok(detail) })
    .try_collect()
    .await
}

fn room(fields: &Fields<'_, '_>, field: usize) -> Option<String> {
    fields
        .nested(field)
        .and_then(|group| conversation_id(&group))
        .filter(|id| id.starts_with("space/") && id.len() <= 1024)
}

fn affects_directory(event: &Value) -> bool {
    matches!(
        event["type"].as_str(),
        Some(
            "messageReceived"
                | "messageUpdated"
                | "messageDeleted"
                | "reactionChanged"
                | "historyLoaded"
                | "messagePinsChanged"
                | "membersResolved"
                | "selfIdentified"
                | "conversationsChanged"
                | "conversationUpdated"
                | "conversationClassified"
                | "historyInvalidated"
                | "conversationRemoved"
                | "gap"
        )
    )
}
