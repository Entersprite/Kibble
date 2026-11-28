use super::{
    GoogleLiveSession,
    labels::{self, Requests, decoding, failure},
    message_address, message_event,
    profiles::embedded_user,
    proto,
    recovery::build_header,
};
use crate::{
    channel_host::Ticket,
    channel_http::{CookieStore, GoogleRpc},
    pblite::Fields,
    service::Failure,
    service_wire::{
        Header, OperationFailure, Request,
        host::{
            Binding, ControlHost, EndpointError, ProviderHandle, Session, encode_reply, journal,
            provider::{commands::until_deadline, media, query::unchanged_since, seconds},
            provider_failure,
            records::{equivalent, identity},
            refusal,
            runtime::now,
        },
    },
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use tokio::sync::watch;

const PAGE_SIZE: usize = 30;

pub struct StarPageRequest {
    header: Header,
    provider: ProviderHandle,
    channel: Ticket,
    deadline: Option<DateTime<Utc>>,
    cursor: Option<String>,
    _permit: Arc<()>,
}

impl StarPageRequest {
    pub(in crate::service_wire::host) fn admit(
        host: &mut ControlHost,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Self, OperationFailure> {
        let (_, provider) = host.provider_target(request, context, now)?;
        let fields = request
            .payload
            .as_object()
            .ok_or_else(|| failure("invalidRequest"))?;
        let cursor = fields
            .get("cursor")
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .filter(|cursor| valid_cursor(cursor))
                    .ok_or_else(|| failure("invalidRequest"))
            })
            .transpose()?;
        let (_, binding) = host.provider_binding(&provider).map_err(|_| overloaded())?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel))
            .ok_or_else(overloaded)?;
        let permit = host.provider_work(&provider.account)?;
        Ok(Self {
            header: request.header.clone(),
            provider,
            channel,
            deadline: request.deadline,
            cursor: cursor.map(String::from),
            _permit: permit,
        })
    }

    pub(in crate::service_wire::host) fn account_id(&self) -> &str {
        &self.provider.account
    }

    pub(in crate::service_wire::host) fn belongs_to(&self, owner: &ProviderHandle) -> bool {
        self.provider.account == owner.account && self.provider.ticket == owner.ticket
    }

    pub(in crate::service_wire::host) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(overloaded()))
    }

    pub(in crate::service_wire::host) async fn run(
        self,
        scope: &GoogleLiveSession<'_>,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Vec<u8>, EndpointError> {
        let connection = (|| {
            let mut host = scope.host().map_err(|_| overloaded())?;
            self.binding(&mut host)?
                .runtime
                .as_ref()
                .map(|runtime| runtime.channel_changes())
                .ok_or_else(overloaded)
        })();
        let mut wire = Requests {
            scope,
            api,
            cookies,
            shutdown: shutdown.clone(),
        };
        let result = match connection {
            Err(error) => Err(error),
            Ok(mut connection) => tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => Err(overloaded()),
                _ = connection.wait_for(|link| link.is_none_or(|link| link.channel != self.channel)) => Err(overloaded()),
                _ = until_deadline(self.deadline, now()) => Err(refusal(Failure::DeadlineExceeded)),
                value = self.read(&mut wire) => value,
            },
        };
        encode_reply(self.header, result)
    }

    fn binding<'a>(&self, host: &'a mut ControlHost) -> Result<&'a mut Binding, OperationFailure> {
        let (_, binding) = host
            .provider_binding(&self.provider)
            .map_err(|_| overloaded())?;
        let channel = binding
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.channel_changes().borrow().map(|link| link.channel));
        if channel != Some(self.channel) {
            return Err(overloaded());
        }
        Ok(binding)
    }

    async fn read<C: CookieStore>(
        &self,
        wire: &mut Requests<'_, '_, C>,
    ) -> Result<Value, OperationFailure> {
        let filter = provider_filter();
        for _ in 0..3 {
            let baseline = {
                let mut host = wire.scope.host().map_err(|_| overloaded())?;
                self.binding(&mut host)?
                    .database
                    .read(|storage| journal::checkpoint(storage, &self.provider.account))
                    .map_err(|_| provider_failure())?
            };
            let response = wire
                .call(
                    "paginated_world",
                    "PaginatedWorldResponse",
                    list_request(&filter, self.cursor.as_deref()),
                    false,
                )
                .await?;
            let mut page = parse_page(response, &filter, self.cursor.as_deref())?;
            let mut host = wire.scope.host().map_err(|_| overloaded())?;
            let committed = self
                .binding(&mut host)?
                .database
                .write(|storage| {
                    if !unchanged_since(storage, &baseline, |event| affects_page(event, &page))? {
                        return Ok(false);
                    }
                    labels::retain_visible(storage, &mut page)?;
                    media::index_query_messages(storage, &page, seconds(now()))?;
                    Ok(true)
                })
                .map_err(|_| provider_failure())?;
            if committed {
                return Ok(page);
            }
        }
        Err(overloaded())
    }
}

pub(super) fn is_starred(message: &Fields<'_, '_>) -> bool {
    message
        .repeated(43)
        .iter()
        .any(|label| label.integer(1) == Some(1))
}

fn parse_page(
    mut response: DynamicMessage,
    filter: &DynamicMessage,
    requested: Option<&str>,
) -> Result<Value, OperationFailure> {
    let Some(Wire::List(sections)) = response.take_field_by_number(1) else {
        return Err(decoding());
    };
    let mut sections = sections.into_iter().filter_map(|section| {
        let Wire::Message(section) = section else {
            return None;
        };
        match section.get_field_by_number(16).as_deref() {
            Some(Wire::Message(address)) if address == filter => Some(section),
            _ => None,
        }
    });
    let mut selected = sections.next().ok_or_else(decoding)?;
    if sections.next().is_some() {
        return Err(decoding());
    }
    let cursor = if selected.get_field_by_number(5).as_deref() == Some(&Wire::Bool(true)) {
        match selected.take_field_by_number(6) {
            Some(Wire::String(cursor))
                if valid_cursor(&cursor) && Some(cursor.as_str()) != requested =>
            {
                Some(cursor)
            }
            _ => return Err(decoding()),
        }
    } else {
        None
    };
    let rows = proto::fields(response).map_err(|_| decoding())?;
    let mut messages = Vec::new();
    let mut members = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for entity in Fields::new(&rows).repeated(7) {
        let Some(row) = entity.nested(3) else {
            continue;
        };
        if row.integer(8).unwrap_or_default() != 0 || !is_starred(&row) {
            continue;
        }
        let Some((id, conversation, thread)) =
            row.nested(1).and_then(|address| message_address(&address))
        else {
            continue;
        };
        if thread.is_empty() {
            continue;
        }
        if messages.len() >= PAGE_SIZE
            || !seen.insert((identity(&conversation), identity(thread), identity(id)))
        {
            return Err(decoding());
        }
        if let Some(member) = row.nested(2).and_then(|user| embedded_user(&user)) {
            let id = member["id"].as_str().ok_or_else(decoding)?;
            members.entry(identity(id)).or_insert(member);
        }
        let mut message = message_event(row, false)
            .ok()
            .flatten()
            .ok_or_else(decoding)?;
        messages.push(message["message"].take());
    }
    Ok(
        json!({"messages":messages,"members":members.into_values().collect::<Vec<_>>(),"nextCursor":cursor}),
    )
}

fn affects_page(event: &Value, page: &Value) -> bool {
    let contains = |rows: &Value, key: &str, candidate: &Value| {
        candidate.as_str().is_some_and(|id| {
            rows.as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row[key].as_str().is_some_and(|value| equivalent(value, id)))
            })
        })
    };
    let scope = |value| contains(&page["messages"], "conversationID", value);
    let member = |value| contains(&page["members"], "id", value);
    let message = |value| contains(&page["messages"], "id", value);
    match event["type"].as_str() {
        Some("gap" | "messageStarChanged") => true,
        Some("historyInvalidated") => event["conversationIDs"]
            .as_array()
            .is_none_or(|scopes| scopes.iter().any(scope)),
        Some("messageReceived" | "messageUpdated") => message(&event["message"]["id"]),
        Some("messageDeleted") => message(&event["id"]),
        Some("reactionChanged") => message(&event["messageID"]),
        Some("conversationRemoved") => scope(&event["conversationID"]),
        Some("conversationUpdated" | "conversationClassified") => {
            scope(&event["conversation"]["id"])
        }
        Some("conversationsChanged") => true,
        Some("selfIdentified") => member(&event["member"]["id"]),
        Some("membersChanged" | "membersResolved") => event["members"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| member(&row["id"]))),
        _ => false,
    }
}

fn provider_filter() -> DynamicMessage {
    let text = |value: &str| {
        Wire::Message(proto::build(
            "WorldEntityExpression",
            [(8, Wire::String(value.into()))],
        ))
    };
    let equals = proto::build(
        "WorldEntityFieldEquals",
        [(1, Wire::I32(2)), (2, text("label")), (3, text("100G"))],
    );
    let expression = proto::build("WorldEntityExpression", [(5, Wire::Message(equals))]);
    let term = proto::build(
        "WorldEntityFilterTerm",
        [(1, Wire::I32(3)), (2, Wire::Message(expression))],
    );
    proto::build(
        "WorldEntityFilter",
        [(1, Wire::List(vec![Wire::Message(term)]))],
    )
}

fn list_request(filter: &DynamicMessage, cursor: Option<&str>) -> DynamicMessage {
    let sorting = proto::build(
        "WorldEntityQueryOptions.SortOptions",
        [(1, Wire::I32(1)), (2, Wire::Bool(true))],
    );
    let hydration = proto::build(
        "WorldEntityQueryOptions.HydrationOptions",
        [(1, Wire::Bool(true))],
    );
    let options = proto::build(
        "WorldEntityQueryOptions",
        [(1, Wire::Message(sorting)), (2, Wire::Message(hydration))],
    );
    let mut sort = proto::build("Sort", [(1, Wire::EnumNumber(4))]);
    if let Some(cursor) = cursor {
        sort.set_field_by_number(2, Wire::String(cursor.into()));
    }
    let section = proto::build(
        "WorldEntitySectionRequest",
        [
            (1, Wire::I32(PAGE_SIZE as i32)),
            (10, Wire::Message(options)),
            (11, Wire::Message(sort)),
            (16, Wire::Message(filter.clone())),
        ],
    );
    proto::build(
        "PaginatedEntityWorldRequest",
        [
            (1, Wire::Message(build_header())),
            (2, Wire::List(vec![Wire::Message(section)])),
            (
                4,
                Wire::List(
                    [4, 2, 5, 6, 7, 3]
                        .into_iter()
                        .map(Wire::EnumNumber)
                        .collect(),
                ),
            ),
            (9, Wire::Bool(false)),
        ],
    )
}

fn valid_cursor(cursor: &str) -> bool {
    (1..=4096).contains(&cursor.len())
}

fn overloaded() -> OperationFailure {
    refusal(Failure::Overloaded)
}
