use super::{Availability, OwnState, Part};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::{Fields as WireFields, Value as Decoded},
    service::Failure,
    service_wire::host::{
        CommandDispatch, CommandOutcome, ProviderIngressError,
        provider::{
            commands::until_deadline,
            fields::Fields,
            google::{
                GoogleLiveError, GoogleLiveSession, GoogleSubmitError, presence::custom_status,
                proto, recovery::build_header,
            },
        },
        records::equivalent,
        refusal,
    },
    service_wire::{OperationFailure, encode_deadline, parse_deadline},
    storage::Error,
};
use chrono::{DateTime, Utc};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Map, Value, json};
use std::{string::String, vec, vec::Vec};
use tokio::sync::watch;

pub(in crate::service_wire::host) enum OwnMutation {
    Custom(Option<Custom>),
    Availability(Availability),
}

impl OwnMutation {
    pub fn decode(command: &Value) -> Result<Self, OperationFailure> {
        let invalid = |_| OperationFailure {
            code: "invalidRequest".into(),
            details: None,
        };
        let fields = Fields::new(command).map_err(invalid)?;
        match fields.text("type").map_err(invalid)? {
            "setStatus" => {
                let custom = fields
                    .value("status")
                    .map(Custom::decode)
                    .transpose()
                    .map_err(invalid)?
                    .flatten();
                Ok(Self::Custom(custom))
            }
            "setAvailability" => {
                let input = fields.object("availability").map_err(invalid)?;
                let availability = match input.text("type").map_err(invalid)? {
                    "automatic" => Availability::Automatic,
                    "away" => Availability::Away,
                    "doNotDisturb" => Availability::DoNotDisturb(
                        parse_deadline(input.text("until").map_err(invalid)?)
                            .map_err(|_| invalid(Error::Codec))?,
                    ),
                    _ => return Err(refusal(Failure::UnsupportedOperation)),
                };
                Ok(Self::Availability(availability))
            }
            _ => Err(refusal(Failure::UnsupportedOperation)),
        }
    }

    fn part(&self) -> Part {
        match self {
            Self::Custom(_) => Part::Custom,
            Self::Availability(_) => Part::Availability,
        }
    }
}

pub(in crate::service_wire::host) struct Custom {
    text: Option<String>,
    unicode: Option<String>,
    emoji: Option<CustomEmoji>,
    expires: Option<DateTime<Utc>>,
}

struct CustomEmoji {
    id: String,
    shortcode: String,
    image_token: Option<String>,
}

impl Custom {
    fn decode(raw: &Value) -> Result<Option<Self>, Error> {
        let fields = Fields::new(raw)?;
        let text = fields.optional_text("text")?.map(String::from);
        let unicode = fields.optional_text("emoji")?.map(String::from);
        fields.optional_text("customEmojiShortcode")?;
        let emoji = if fields.value("customEmoji").is_some() {
            let emoji = fields.object("customEmoji")?;
            Some(CustomEmoji {
                id: emoji.text("id")?.into(),
                shortcode: emoji.text("shortcode")?.into(),
                image_token: emoji.optional_text("imageToken")?.map(String::from),
            })
        } else {
            None
        };
        let expires = fields
            .optional_text("expiresAt")?
            .map(parse_deadline)
            .transpose()
            .map_err(|_| Error::Codec)?;
        Ok(
            (text.is_some() || unicode.is_some() || emoji.is_some()).then_some(Self {
                text,
                unicode,
                emoji,
                expires,
            }),
        )
    }

    fn wire(&self) -> DynamicMessage {
        let mut fields = Vec::new();
        if let Some(text) = &self.text {
            fields.push((1, Wire::String(text.clone())));
        }
        let mut emoji = Vec::new();
        if let Some(unicode) = &self.unicode {
            emoji.push((1, Wire::String(unicode.clone())));
        }
        if let Some(custom) = &self.emoji {
            emoji.push((
                2,
                Wire::Message(proto::build(
                    "CustomEmoji",
                    [
                        (1, Wire::String(custom.id.clone())),
                        (3, Wire::String(custom.shortcode.clone())),
                    ],
                )),
            ));
        }
        if !emoji.is_empty() {
            fields.push((4, Wire::Message(proto::build("Emoji", emoji))));
        }
        proto::build("CustomStatus", fields)
    }

    fn fallback(&self) -> Value {
        let mut fields = Map::new();
        if let Some(text) = &self.text {
            fields.insert("text".into(), json!(text));
        }
        if let Some(unicode) = &self.unicode {
            fields.insert("emoji".into(), json!(unicode));
        }
        if let Some(emoji) = &self.emoji {
            let mut identity = json!({"id":emoji.id, "shortcode":emoji.shortcode});
            if let Some(token) = &emoji.image_token {
                identity["imageToken"] = json!(token);
            }
            fields.insert("customEmoji".into(), identity);
            fields.insert("customEmojiShortcode".into(), json!(emoji.shortcode));
        }
        if let Some(expiry) = self.expires.and_then(|expiry| encode_deadline(expiry).ok()) {
            fields.insert("expiresAt".into(), json!(expiry));
        }
        Value::Object(fields)
    }
}

impl GoogleLiveSession<'_> {
    pub(in crate::service_wire::host) async fn submit_own_status(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        dispatch: CommandDispatch,
        command: &Value,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<Vec<u8>, GoogleSubmitError> {
        let (member, state) = {
            let mut host = self.host()?;
            let (record, binding) = host
                .provider_binding(self.provider)
                .map_err(GoogleLiveError::from)?;
            (
                record.self_id,
                binding
                    .runtime
                    .as_ref()
                    .map(|status| status.own_state.clone()),
            )
        };
        let (Ok(mutation), Some(state)) = (OwnMutation::decode(command), state) else {
            return self.finish_own_status(dispatch, CommandOutcome::StatusRejected);
        };
        let part = mutation.part();
        let lock = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return self.finish_own_status(dispatch, CommandOutcome::StatusRejected),
            _ = until_deadline(dispatch.deadline(), clock()) => return self.finish_own_status(dispatch, CommandOutcome::StatusRejected),
            lock = state.acquire(part) => lock,
        };
        if !self
            .host()?
            .command_can_submit(&dispatch, self.provider, command, clock())
        {
            return self.finish_own_status(dispatch, CommandOutcome::StatusRejected);
        }
        let Some(write) = state.begin(part, lock) else {
            return self.finish_own_status(dispatch, CommandOutcome::StatusRejected);
        };
        let mut context = Context {
            scope: self,
            api,
            cookies,
            shutdown,
            member,
        };
        match mutation {
            OwnMutation::Custom(custom) => {
                let outcome = context.call(custom_request(custom.as_ref())).await;
                let response = match outcome {
                    Ok(response) => response,
                    Err(error) => return self.finish_own_status(dispatch, error),
                };
                let Some(answer) = response.user() else {
                    return self.finish_own_status(dispatch, CommandOutcome::Submitted);
                };
                let status = if answer.nested(6).is_some() {
                    custom_status(&answer, clock()).unwrap_or(Value::Null)
                } else {
                    custom.as_ref().map_or(Value::Null, Custom::fallback)
                };
                let event =
                    json!({"type":"statusChanged", "member":context.member, "status":status});
                self.host()?
                    .complete_command_event(dispatch, CommandOutcome::Submitted, &event, clock())
                    .map(|(reply, _)| reply)
                    .map_err(GoogleSubmitError::Endpoint)
            }
            OwnMutation::Availability(selected) => {
                let current = state.snapshot().current.unwrap_or_default();
                let first = match context.call(dnd_request(selected, current, clock())).await {
                    Ok(response) => response,
                    Err(error) => return self.finish_own_status(dispatch, error),
                };
                let mut accepted = CommandOutcome::Submitted;
                let mut confirmed = first;
                if matches!(selected, Availability::Automatic | Availability::Away) {
                    let still_current =
                        self.host()?
                            .command_can_submit(&dispatch, self.provider, command, clock());
                    let shared = if still_current {
                        context
                            .call(sharing_request(selected == Availability::Automatic))
                            .await
                    } else {
                        Err(CommandOutcome::StatusRejected)
                    };
                    match shared {
                        Ok(response) => confirmed = response,
                        Err(CommandOutcome::AuthenticationLost) => {
                            return self
                                .finish_own_status(dispatch, CommandOutcome::AuthenticationLost);
                        }
                        Err(error) => accepted = error,
                    }
                }
                let at = clock();
                let availability = confirmed
                    .user()
                    .map_or(selected, |answer| selected.answering(&answer, at));
                let Some(event) = availability.event() else {
                    return self.finish_own_status(dispatch, CommandOutcome::Indeterminate);
                };
                let (reply, committed) = self
                    .host()?
                    .complete_command_event(dispatch, accepted, &event, at)
                    .map_err(GoogleSubmitError::Endpoint)?;
                if committed {
                    write.settled_availability(
                        availability,
                        matches!(accepted, CommandOutcome::Submitted),
                    );
                }
                Ok(reply)
            }
        }
    }

    fn finish_own_status(
        &self,
        dispatch: CommandDispatch,
        outcome: CommandOutcome,
    ) -> Result<Vec<u8>, GoogleSubmitError> {
        self.host()?
            .complete_command(dispatch, outcome)
            .map_err(GoogleSubmitError::Endpoint)
    }

    pub(in crate::service_wire::host) fn own_state(
        &self,
    ) -> Result<Option<OwnState>, ProviderIngressError> {
        let mut host = self.host().map_err(|_| Error::Conflict)?;
        let (_, binding) = host.provider_binding(self.provider)?;
        Ok(binding
            .runtime
            .as_ref()
            .map(|runtime| runtime.own_state.clone()))
    }
}

struct Context<'a, 'session, C> {
    scope: &'a GoogleLiveSession<'session>,
    api: &'a GoogleRpc,
    cookies: &'a mut C,
    shutdown: watch::Receiver<bool>,
    member: String,
}

struct Request {
    method: &'static str,
    reply: &'static str,
    body: DynamicMessage,
}

struct Answer(Decoded<'static>);

impl Answer {
    fn user(&self) -> Option<WireFields<'_, '_>> {
        WireFields::new(&self.0).nested(1)
    }
}

impl<C: CookieStore> Context<'_, '_, C> {
    async fn call(&mut self, request: Request) -> Result<Answer, CommandOutcome> {
        let response = self
            .api
            .call(
                RpcRequest {
                    method: request.method,
                    body: request.body.encode_to_vec(),
                    xsrf_token: self.scope.xsrf_token,
                    maximum_response_bytes: 64 * 1024,
                },
                self.cookies,
                self.shutdown.clone(),
            )
            .await;
        let response = match response {
            Err(error) if error.definitely_not_sent() => {
                return Err(CommandOutcome::StatusRejected);
            }
            Ok(response) if response.status == 401 => {
                return Err(CommandOutcome::AuthenticationLost);
            }
            Ok(response) if (400..500).contains(&response.status) => {
                return Err(CommandOutcome::StatusRejected);
            }
            Ok(response) if response.status == 200 => response,
            _ => return Err(CommandOutcome::Indeterminate),
        };
        let answer = response
            .candidates()
            .find_map(|(_, bytes)| {
                Some(Answer(
                    proto::fields(proto::decode(request.reply, &bytes).ok()?).ok()?,
                ))
            })
            .ok_or(CommandOutcome::Indeterminate)?;
        let user = answer
            .user()
            .and_then(|user| user.nested(1))
            .and_then(|id| id.text(1));
        if user.is_some_and(|id| !id.is_empty() && !equivalent(id, &self.member)) {
            return Err(CommandOutcome::AuthenticationLost);
        }
        Ok(answer)
    }
}

fn custom_request(custom: Option<&Custom>) -> Request {
    let mut fields = vec![(100, Wire::Message(build_header()))];
    if let Some(custom) = custom {
        fields.push((1, Wire::Message(custom.wire())));
        if let Some(expiry) = custom.expires {
            fields.push((2, Wire::I64(expiry.timestamp_micros())));
        }
    } else {
        fields.push((3, Wire::I64(0)));
    }
    Request {
        method: "set_custom_status",
        reply: "SetCustomStatusResponse",
        body: proto::build("SetCustomStatusRequest", fields),
    }
}

fn dnd_request(selected: Availability, current: Availability, now: DateTime<Utc>) -> Request {
    let duration = match selected {
        Availability::DoNotDisturb(until) => {
            (until - now).num_microseconds().unwrap_or(i64::MAX).max(0)
        }
        _ => 0,
    };
    let current = if matches!(current, Availability::DoNotDisturb(until) if until > now) {
        2
    } else {
        1
    };
    Request {
        method: "set_dnd_duration",
        reply: "SetDndDurationResponse",
        body: proto::build(
            "SetDndDurationRequest",
            [
                (1, Wire::I64(duration)),
                (2, Wire::EnumNumber(current)),
                (100, Wire::Message(build_header())),
            ],
        ),
    }
}

fn sharing_request(shared: bool) -> Request {
    Request {
        method: "set_presence_shared",
        reply: "SetPresenceSharedResponse",
        body: proto::build(
            "SetPresenceSharedRequest",
            [
                (1, Wire::Bool(shared)),
                (100, Wire::Message(build_header())),
            ],
        ),
    }
}
