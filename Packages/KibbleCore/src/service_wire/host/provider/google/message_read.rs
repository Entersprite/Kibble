use super::{message_address, message_event, proto, rich_message};
use crate::{pblite::Fields, service_wire::host::records::equivalent};
use prost_reflect::{DynamicMessage, Value as WireValue, prost::Message};
use serde_json::{Value as Json, json};
use std::{string::String, sync::Arc, vec, vec::Vec};

const MAX_BINARY_BYTES: usize = 16 * 1024 * 1024;
pub(super) const THREAD_PAGE_SIZE: i32 = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleReadError {
    InvalidAddress,
    InvalidResponse,
    MismatchedMessage,
    UnsupportedMessage,
    #[cfg(feature = "provider-http")]
    HttpStatus(u16),
    #[cfg(feature = "provider-http")]
    Transport(crate::channel_http::RpcError),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Purpose {
    Message,
    SparseForward(i64),
    Reactions,
}

/// An exact Google Chat address captured by the trusted provider owner.
/// This is an adapter input and is not an operation accepted from a client.
#[derive(Clone, Eq, PartialEq)]
pub struct GoogleMessageRead {
    conversation: String,
    thread: String,
    message: String,
    purpose: Purpose,
    scope: Option<ReadScope>,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct ReadScope {
    pub provider: u64,
    pub delivery: Arc<str>,
    pub aid: i64,
    pub position: usize,
    pub checkpoint: Option<Arc<[u8]>>,
}

/// Validated provider data for one addressed request.
pub struct GoogleMessageReadback {
    pub(super) request: GoogleMessageRead,
    pub(super) event: Json,
}

impl GoogleMessageReadback {
    pub fn event(&self) -> &Json {
        &self.event
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn for_repeat(&self, request: &GoogleMessageRead) -> Option<Self> {
        let original = &self.request;
        if original.purpose != request.purpose
            || original.conversation != request.conversation
            || original.thread != request.thread
            || original.message != request.message
        {
            return None;
        }
        let same_prefix = original
            .scope
            .as_ref()
            .zip(request.scope.as_ref())
            .is_some_and(|(a, b)| {
                a.provider == b.provider && a.delivery == b.delivery && a.checkpoint == b.checkpoint
            });
        same_prefix.then(|| Self {
            request: request.clone(),
            event: self.event.clone(),
        })
    }
}

impl GoogleMessageRead {
    pub const CLIENT_VERSION: i64 = 2_440_378_181_258;

    pub fn message(
        conversation: &str,
        thread: &str,
        message: &str,
    ) -> Result<Self, GoogleReadError> {
        Self::new(conversation, thread, message, Purpose::Message)
    }

    pub fn sparse_forward(
        conversation: &str,
        thread: &str,
        message: &str,
        created_at: i64,
    ) -> Result<Self, GoogleReadError> {
        if created_at <= 0 {
            return Err(GoogleReadError::InvalidAddress);
        }
        Self::new(
            conversation,
            thread,
            message,
            Purpose::SparseForward(created_at),
        )
    }

    pub fn reactions(
        conversation: &str,
        thread: &str,
        message: &str,
    ) -> Result<Self, GoogleReadError> {
        Self::new(conversation, thread, message, Purpose::Reactions)
    }

    fn new(
        conversation: &str,
        thread: &str,
        message: &str,
        purpose: Purpose,
    ) -> Result<Self, GoogleReadError> {
        if group(conversation).is_none() || thread.is_empty() || message.is_empty() {
            return Err(GoogleReadError::InvalidAddress);
        }
        Ok(Self {
            conversation: conversation.into(),
            thread: thread.into(),
            message: message.into(),
            purpose,
            scope: None,
        })
    }

    pub(super) fn bind(&mut self, scope: ReadScope) {
        self.scope = Some(scope);
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn is_reaction(&self) -> bool {
        self.purpose == Purpose::Reactions
    }

    pub(super) fn conversation(&self) -> &str {
        &self.conversation
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn missing_reaction(&self) -> Option<GoogleMessageReadback> {
        self.is_reaction().then(|| GoogleMessageReadback {
            request: self.clone(),
            event: json!({"type":"historyInvalidated","conversationIDs":[self.conversation]}),
        })
    }

    pub fn method(&self) -> &'static str {
        match self.purpose {
            Purpose::Reactions => "list_messages",
            _ => "get_message",
        }
    }

    pub fn request_body(&self, client_version: i64) -> Vec<u8> {
        let (group_field, group_type, id) =
            group(&self.conversation).expect("validated conversation address");
        let identity = proto::build(group_type, [(1, WireValue::String(id.into()))]);
        let group = proto::build("GroupId", [(group_field, WireValue::Message(identity))]);
        let topic = proto::build(
            "TopicId",
            [
                (2, WireValue::String(self.thread.clone())),
                (3, WireValue::Message(group)),
            ],
        );
        let parent = proto::build("MessageParentId", [(4, WireValue::Message(topic))]);
        let header = proto::build(
            "RequestHeader",
            [
                (2, WireValue::EnumNumber(3)),
                (3, WireValue::I64(client_version)),
            ],
        );
        if self.purpose == Purpose::Reactions {
            proto::build(
                "ListMessagesRequest",
                [
                    (1, WireValue::Message(parent)),
                    (2, WireValue::I32(THREAD_PAGE_SIZE)),
                    (100, WireValue::Message(header)),
                ],
            )
            .encode_to_vec()
        } else {
            let message = proto::build(
                "MessageId",
                [
                    (1, WireValue::Message(parent)),
                    (2, WireValue::String(self.message.clone())),
                ],
            );
            proto::build(
                "GetMessageRequest",
                [
                    (1, WireValue::Message(message)),
                    (100, WireValue::Message(header)),
                ],
            )
            .encode_to_vec()
        }
    }

    /// Interpret a single binary RPC body. A page without the addressed
    /// message cannot establish its current reactions.
    pub fn decode_response(
        &self,
        bytes: &[u8],
    ) -> Result<Option<GoogleMessageReadback>, GoogleReadError> {
        if !(1..=MAX_BINARY_BYTES).contains(&bytes.len()) {
            return Err(GoogleReadError::InvalidResponse);
        }
        let schema = if self.purpose == Purpose::Reactions {
            "ListMessagesResponse"
        } else {
            "GetMessageResponse"
        };
        let mut response =
            proto::decode(schema, bytes).map_err(|_| GoogleReadError::InvalidResponse)?;
        let messages = match response.take_field_by_number(1) {
            Some(WireValue::Message(message)) => vec![WireValue::Message(message)],
            Some(WireValue::List(messages)) => messages,
            None => return Ok(None),
            _ => return Err(GoogleReadError::InvalidResponse),
        };
        let mut result = None;
        for message in messages {
            let WireValue::Message(message) = message else {
                return Err(GoogleReadError::InvalidResponse);
            };
            if self.purpose == Purpose::Reactions && !self.matches_id(&message) {
                continue;
            }
            if result.is_some() {
                return Err(GoogleReadError::MismatchedMessage);
            }
            result = Some(GoogleMessageReadback {
                request: self.clone(),
                event: self.decode_message(message)?,
            });
        }
        Ok(result)
    }

    fn matches_id(&self, message: &DynamicMessage) -> bool {
        let identifier = message.get_field_by_number(1);
        let Some(WireValue::Message(identifier)) = identifier.as_deref() else {
            return false;
        };
        let id = identifier.get_field_by_number(2);
        matches!(id.as_deref(), Some(WireValue::String(id)) if equivalent(id, &self.message))
    }

    fn decode_message(&self, message: DynamicMessage) -> Result<Json, GoogleReadError> {
        let value = proto::fields(message).map_err(|_| GoogleReadError::InvalidResponse)?;
        let message = Fields::new(&value);
        let address = message
            .nested(1)
            .ok_or(GoogleReadError::MismatchedMessage)?;
        let (id, conversation, thread) =
            message_address(&address).ok_or(GoogleReadError::MismatchedMessage)?;
        if !equivalent(&self.message, id)
            || !equivalent(&self.conversation, &conversation)
            || !equivalent(&self.thread, thread)
        {
            return Err(GoogleReadError::MismatchedMessage);
        }
        match self.purpose {
            Purpose::Reactions => {
                return Ok(json!({
                    "type":"reactionChanged", "messageID":self.message, "reactions":rich_message::reactions(&message)
                }));
            }
            Purpose::SparseForward(created_at) => {
                let reference = message
                    .nested(37)
                    .and_then(|reference| reference.integer(15));
                if message.integer(3) != Some(created_at)
                    || message.integer(8).unwrap_or(0) != 0
                    || reference != Some(2)
                {
                    return Err(GoogleReadError::MismatchedMessage);
                }
            }
            Purpose::Message => {}
        }
        let event = message_event(message, false)
            .map_err(|_| GoogleReadError::UnsupportedMessage)?
            .ok_or(GoogleReadError::MismatchedMessage)?;
        if matches!(self.purpose, Purpose::SparseForward(_))
            && event["message"]["content"]["forwarded"].is_null()
        {
            return Err(GoogleReadError::MismatchedMessage);
        }
        Ok(event)
    }

    #[cfg(feature = "provider-http")]
    pub async fn fetch(
        &self,
        api: &crate::channel_http::GoogleRpc,
        xsrf_token: Option<&str>,
        cookies: &mut impl crate::channel_http::CookieStore,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Option<GoogleMessageReadback>, GoogleReadError> {
        use crate::channel_http::RpcRequest;

        let response = api
            .call(
                RpcRequest {
                    method: self.method(),
                    body: self.request_body(Self::CLIENT_VERSION),
                    xsrf_token,
                    maximum_response_bytes: MAX_BINARY_BYTES,
                },
                cookies,
                shutdown,
            )
            .await
            .map_err(GoogleReadError::Transport)?;
        if response.status != 200 {
            return Err(GoogleReadError::HttpStatus(response.status));
        }
        let mut missing = false;
        let mut failure = GoogleReadError::InvalidResponse;
        for (_, candidate) in response.candidates() {
            match self.decode_response(candidate.as_ref()) {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => missing = true,
                Err(error) if error != GoogleReadError::InvalidResponse => failure = error,
                Err(_) => {}
            }
        }
        if missing && failure == GoogleReadError::InvalidResponse {
            return Ok(None);
        }
        Err(failure)
    }
}

pub(super) fn group(conversation: &str) -> Option<(u32, &'static str, &str)> {
    let (kind, id) = conversation.split_once('/')?;
    if id.is_empty() {
        return None;
    }
    match kind {
        "space" => Some((1, "SpaceId", id)),
        "dm" => Some((3, "DmId", id)),
        _ => None,
    }
}
