use super::{
    ChannelDelivery, DecodedEvent, GoogleLiveError, GoogleLiveSession, GoogleMessageRead,
    ProviderDelivery, ProviderIngressError, ReadScope,
    cursor::{Cursor, CursorError, Scope},
    live::{LiveClaim, READBACK_DEADLINE},
    message_read::group,
    proto, translate,
};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcError, RpcRequest, WebChannelHttp},
    pblite::Fields,
    provider_batch::{self, Checkpoints},
    service_wire::host::records::equivalent,
    storage::Error,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use core::ops::Range;
use prost_reflect::{DynamicMessage, Value as WireValue, prost::Message};
use serde_json::json;
use std::{format, sync::Arc, vec::Vec};
use tokio::{sync::watch, time};

const PAGE_COUNT: usize = 8;
const PAGE_SIZE: i32 = 100;
const SERVER_CUTOFF: i32 = 1_000;
const RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// A high watermark obtained by the account owner from the provider directory.
#[derive(Clone, Copy)]
pub enum GoogleRecoveryTarget<'a> {
    User { through: i64 },
    Group { conversation: &'a str, through: i64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleRecoveryError {
    Cancelled,
    Session(GoogleLiveError),
    Transport(RpcError),
    HttpStatus(u16),
    MissingBaseline,
    InvalidCursor,
    AccountMismatch,
    InvalidRange,
    InvalidResponse,
    NoProgress,
    PageBudget,
    Ingress(ProviderIngressError),
}

impl From<ProviderIngressError> for GoogleRecoveryError {
    fn from(error: ProviderIngressError) -> Self {
        Self::Ingress(error)
    }
}

impl From<GoogleLiveError> for GoogleRecoveryError {
    fn from(error: GoogleLiveError) -> Self {
        Self::Session(error)
    }
}

impl From<CursorError> for GoogleRecoveryError {
    fn from(error: CursorError) -> Self {
        match error {
            CursorError::MissingBaseline => Self::MissingBaseline,
            CursorError::Invalid => Self::InvalidCursor,
            CursorError::AccountMismatch => Self::AccountMismatch,
        }
    }
}

impl<'a> GoogleRecoveryTarget<'a> {
    fn upper(self) -> i64 {
        match self {
            Self::User { through } | Self::Group { through, .. } => through,
        }
    }

    fn scope(self) -> Scope<'a> {
        match self {
            Self::User { .. } => Scope::User,
            Self::Group { conversation, .. } => Scope::Group(conversation),
        }
    }

    fn invalidation(self) -> DecodedEvent {
        let event = match self {
            Self::User { .. } => json!({"type":"historyInvalidated"}),
            Self::Group { conversation, .. } => {
                json!({"type":"historyInvalidated","conversationIDs":[conversation]})
            }
        };
        DecodedEvent::Canonical(event)
    }

    fn request(self, from: i64) -> Result<(&'static str, Vec<u8>), GoogleRecoveryError> {
        let header = build_header();
        let range = proto::build(
            "CatchUpRange",
            [(1, WireValue::I64(from)), (2, WireValue::I64(self.upper()))],
        );
        let (method, request) = match self {
            Self::User { .. } => (
                "catch_up_user",
                proto::build(
                    "CatchUpUserRequest",
                    [
                        (1, WireValue::Message(range)),
                        (2, WireValue::I32(PAGE_SIZE)),
                        (3, WireValue::I32(SERVER_CUTOFF)),
                        (100, WireValue::Message(header)),
                    ],
                ),
            ),
            Self::Group { conversation, .. } => {
                let (field, name, id) =
                    group(conversation).ok_or(GoogleRecoveryError::InvalidRange)?;
                let address = proto::build(
                    "GroupId",
                    [(
                        field,
                        WireValue::Message(proto::build(name, [(1, WireValue::String(id.into()))])),
                    )],
                );
                (
                    "catch_up_group",
                    proto::build(
                        "CatchUpGroupRequest",
                        [
                            (1, WireValue::Message(address)),
                            (2, WireValue::Message(range)),
                            (3, WireValue::I32(PAGE_SIZE)),
                            (4, WireValue::I32(SERVER_CUTOFF)),
                            (100, WireValue::Message(header)),
                        ],
                    ),
                )
            }
        };
        Ok((method, request.encode_to_vec()))
    }
}

pub(super) fn build_header() -> DynamicMessage {
    proto::build(
        "RequestHeader",
        [
            (2, WireValue::EnumNumber(3)),
            (3, WireValue::I64(GoogleMessageRead::CLIENT_VERSION)),
        ],
    )
}

enum Coverage {
    Complete,
    Paginated,
    Invalidate,
}

struct Page {
    coverage: Coverage,
    events: Vec<RecoveryEvent>,
}

struct RecoveryEvent {
    revision: i64,
    bodies: Vec<DecodedEvent>,
}

impl Page {
    fn decode(
        bytes: &[u8],
        scope: GoogleRecoveryTarget<'_>,
        from: i64,
        now: DateTime<Utc>,
        echoes: super::OwnEchoes<'_>,
    ) -> Result<Self, GoogleRecoveryError> {
        let mut raw = proto::decode("CatchUpResponse", bytes)
            .map_err(|_| GoogleRecoveryError::InvalidResponse)?;
        let coverage = match raw.take_field_by_number(2) {
            Some(WireValue::EnumNumber(1)) => Coverage::Complete,
            Some(WireValue::EnumNumber(2)) => Coverage::Paginated,
            Some(WireValue::EnumNumber(3..=5)) => Coverage::Invalidate,
            _ => return Err(GoogleRecoveryError::InvalidResponse),
        };
        if matches!(coverage, Coverage::Invalidate) {
            return Ok(Self {
                coverage,
                events: Vec::new(),
            });
        }
        let values = match raw.take_field_by_number(1) {
            Some(WireValue::List(values)) => values,
            None => Vec::new(),
            _ => return Err(GoogleRecoveryError::InvalidResponse),
        };
        let parts =
            proto::repeated_parts(bytes, 1).map_err(|_| GoogleRecoveryError::InvalidResponse)?;
        if values.len() != parts.len() || values.len() > SERVER_CUTOFF as usize {
            return Err(GoogleRecoveryError::InvalidResponse);
        }
        let mut events = values
            .into_iter()
            .zip(parts)
            .map(|(value, raw)| RecoveryEvent::decode(value, raw, scope, from, now, echoes))
            .collect::<Result<Vec<_>, _>>()?;
        events.sort_by_key(|event| event.revision);
        if matches!(coverage, Coverage::Paginated) {
            let last = events.last().ok_or(GoogleRecoveryError::NoProgress)?;
            if last.revision <= from {
                return Err(GoogleRecoveryError::NoProgress);
            }
            if last.revision == scope.upper() {
                return Err(GoogleRecoveryError::InvalidResponse);
            }
        }
        Ok(Self { coverage, events })
    }

    fn delivery(
        self,
        scope: GoogleRecoveryTarget<'_>,
        id: Arc<str>,
        ticket: u64,
        checkpoint: Option<Arc<[u8]>>,
    ) -> Result<(ChannelDelivery, i64), GoogleRecoveryError> {
        let next = match self.coverage {
            Coverage::Paginated => {
                self.events
                    .last()
                    .ok_or(GoogleRecoveryError::NoProgress)?
                    .revision
            }
            _ => scope.upper(),
        };
        let mut events = Vec::new();
        if matches!(self.coverage, Coverage::Invalidate) {
            events.push(scope.invalidation());
        }
        for event in self.events {
            for mut body in event.bodies {
                if !provider_batch::accepts_ingress(
                    events.len() + 1,
                    0,
                    0,
                    Checkpoints {
                        previous_bytes: checkpoint.as_deref().map_or(0, <[u8]>::len),
                        next_bytes: 0,
                    },
                ) {
                    return Err(ProviderIngressError::Storage(Error::FrameTooLarge).into());
                }
                if let DecodedEvent::Read { request, .. } = &mut body {
                    request.bind(ReadScope {
                        provider: ticket,
                        delivery: Arc::clone(&id),
                        aid: event.revision,
                        position: events.len(),
                        checkpoint: checkpoint.clone(),
                    });
                }
                events.push(body);
            }
        }
        Ok((
            ChannelDelivery {
                checkpoint,
                updated_checkpoint: None,
                events,
            },
            next,
        ))
    }
}

impl RecoveryEvent {
    fn decode(
        value: WireValue,
        raw: &[u8],
        scope: GoogleRecoveryTarget<'_>,
        from: i64,
        now: DateTime<Utc>,
        echoes: super::OwnEchoes<'_>,
    ) -> Result<Self, GoogleRecoveryError> {
        let WireValue::Message(event) = value else {
            return Err(GoogleRecoveryError::InvalidResponse);
        };
        let opaque = proto::lost_event_fields(&event, raw)
            .map_err(|_| GoogleRecoveryError::InvalidResponse)?;
        let event = proto::fields(event).map_err(|_| GoogleRecoveryError::InvalidResponse)?;
        let fields = Fields::new(&event);
        let revision_field = match scope {
            GoogleRecoveryTarget::User { .. } => 6,
            GoogleRecoveryTarget::Group { conversation, .. } => {
                if let Some(group) = fields.nested(1) {
                    if !super::conversation_id(&group)
                        .is_some_and(|id| equivalent(&id, conversation))
                    {
                        return Err(GoogleRecoveryError::InvalidResponse);
                    }
                }
                7
            }
        };
        let revision = fields
            .nested(revision_field)
            .and_then(|value| value.integer(1))
            .filter(|revision| *revision > 0 && (from..=scope.upper()).contains(revision))
            .ok_or(GoogleRecoveryError::InvalidResponse)?;
        let mut bodies = Vec::new();
        let mut emit = |body| {
            bodies.push(body);
            Ok(())
        };
        if let Some(body) = event.envelope_field(4) {
            let tag = super::type_tag(body)
                .or_else(|| fields.integer(3))
                .or(Some(0));
            translate(body, tag, now, echoes, &mut emit)?;
        }
        if let Some(secondary) = event.envelope_field(8).and_then(|value| value.array()) {
            for body in secondary {
                translate(body, super::type_tag(body), now, echoes, &mut emit)?;
            }
        }
        if opaque {
            bodies.push(DecodedEvent::Canonical(json!({
                "type":"googlechat.recovery.unmapped","protobuf":STANDARD.encode(raw)
            })));
        }
        if let GoogleRecoveryTarget::Group { conversation, .. } = scope {
            if bodies.iter().any(|body| {
                body.mapped_conversation()
                    .is_some_and(|id| !equivalent(id, conversation))
            }) {
                return Err(GoogleRecoveryError::InvalidResponse);
            }
        }
        Ok(Self { revision, bodies })
    }
}

impl GoogleLiveSession<'_> {
    /// Recover one scope through a directory-provided revision before starting
    /// live delivery. Pages commit as non-live journal events.
    pub async fn recover(
        &self,
        transport: &WebChannelHttp,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        target: GoogleRecoveryTarget<'_>,
        now: DateTime<Utc>,
    ) -> Result<(), GoogleRecoveryError> {
        let cancellation = shutdown.clone();
        let api = transport.rpc(self.api_key.into());
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Err(GoogleRecoveryError::Cancelled),
            result = async {
                let _claim = LiveClaim::acquire(&self.provider.live)?;
                self.recover_scope(&api, cookies, cancellation, target, now).await.map(|_| ())
            } => result,
        }
    }

    pub(super) async fn recover_scope(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        target: GoogleRecoveryTarget<'_>,
        now: DateTime<Utc>,
    ) -> Result<Option<Range<i64>>, GoogleRecoveryError> {
        if target.upper() <= 0
            || matches!(target, GoogleRecoveryTarget::Group { conversation, .. } if group(conversation).is_none())
        {
            return Err(GoogleRecoveryError::InvalidRange);
        }
        let (mut cursor, mut checkpoint) = {
            let mut host = self.host()?;
            let (account, _) = host.provider_binding(self.provider)?;
            let checkpoint: Option<Arc<[u8]>> =
                host.provider_checkpoint(self.provider)?.map(Arc::from);
            (
                Cursor::read(checkpoint.as_deref(), &account.self_id)?,
                checkpoint,
            )
        };
        let initial = cursor.position(target.scope());
        let mut readback_proven = true;
        let recovery = uuid::Uuid::new_v4();
        for page_number in 0..PAGE_COUNT {
            let before = cursor.position(target.scope());
            if before >= target.upper()
                || (before == 0 && matches!(target, GoogleRecoveryTarget::User { .. }))
            {
                return Ok(None);
            }
            let page = if before == 0 {
                Page {
                    coverage: Coverage::Invalidate,
                    events: Vec::new(),
                }
            } else {
                self.authorize()?;
                let (method, body) = target.request(before)?;
                let response = api
                    .call(
                        RpcRequest {
                            method,
                            body,
                            xsrf_token: self.xsrf_token,
                            maximum_response_bytes: RESPONSE_BYTES,
                        },
                        cookies,
                        shutdown.clone(),
                    )
                    .await
                    .map_err(GoogleRecoveryError::Transport)?;
                if response.status != 200 {
                    return Err(GoogleRecoveryError::HttpStatus(response.status));
                }
                let mut result = Err(GoogleRecoveryError::InvalidResponse);
                let mut host = self.host()?;
                let (account, binding) = host.provider_binding(self.provider)?;
                let echoes = super::OwnEchoes {
                    member: &account.self_id,
                    forwards: &binding.own_forwards,
                };
                for (_, candidate) in response.candidates() {
                    let decoded = Page::decode(candidate.as_ref(), target, before, now, echoes);
                    if decoded.is_ok()
                        || matches!(result, Err(GoogleRecoveryError::InvalidResponse))
                    {
                        result = decoded;
                    }
                    if result.is_ok() {
                        break;
                    }
                }
                result?
            };
            let complete = matches!(page.coverage, Coverage::Complete);
            let id: Arc<str> = Arc::from(format!("google-recovery:{recovery}:{page_number}"));
            let (delivery, next) = page.delivery(
                target,
                Arc::clone(&id),
                self.provider.ticket,
                checkpoint.clone(),
            )?;
            let readbacks = time::timeout(
                READBACK_DEADLINE,
                self.resolve(&delivery, api, cookies, shutdown.clone(), true),
            )
            .await
            .map_err(|_| GoogleLiveError::ReadbackDeadline)??;
            readback_proven &= !readbacks
                .iter()
                .any(|proof| proof.event()["type"] == "historyInvalidated");
            let encoded = delivery.encode(readbacks)?;
            let events: Vec<_> = encoded.iter().map(Vec::as_slice).collect();
            cursor.advance(target.scope(), next);
            let updated: Arc<[u8]> = Arc::from(cursor.encode()?);
            self.host()?.commit_provider(
                self.provider,
                &ProviderDelivery {
                    id: &id,
                    events: &events,
                    previous_checkpoint: checkpoint.as_deref(),
                    checkpoint: Some(&updated),
                    is_live: false,
                },
                now,
            )?;
            checkpoint = Some(updated);
            if next == target.upper() {
                return Ok((complete && readback_proven).then_some(initial..next));
            }
        }
        Err(GoogleRecoveryError::PageBudget)
    }
}
