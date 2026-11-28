use super::{CommandOutcome, RESPONSE_BYTES, parent, proto};
use crate::{
    channel_http::{CookieStore, GoogleRpc, RpcRequest},
    pblite::Fields,
    service_wire::host::{provider::forward::ForwardAddress, records::equivalent},
};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};
use tokio::sync::watch;
use unicode_segmentation::UnicodeSegmentation;

use super::super::{
    message_address, message_event, message_read::THREAD_PAGE_SIZE, recovery::build_header, web_url,
};

pub(super) struct VerifiedForward {
    pub target: DynamicMessage,
    pub snapshot: Option<Value>,
}

pub(super) async fn verify(
    source: ForwardAddress<'_>,
    api: &GoogleRpc,
    cookies: &mut impl CookieStore,
    shutdown: watch::Receiver<bool>,
    xsrf: Option<&str>,
) -> Result<VerifiedForward, CommandOutcome> {
    let parent = parent(source.conversation, source.thread).ok_or(CommandOutcome::NotSubmitted)?;
    let body = proto::build(
        "ListMessagesRequest",
        [
            (1, Wire::Message(parent)),
            (2, Wire::I32(THREAD_PAGE_SIZE)),
            (100, Wire::Message(build_header())),
        ],
    )
    .encode_to_vec();
    let response = api
        .call(
            RpcRequest {
                method: "list_messages",
                body,
                xsrf_token: xsrf,
                maximum_response_bytes: RESPONSE_BYTES,
            },
            cookies,
            shutdown,
        )
        .await
        .map_err(|_| CommandOutcome::NotSubmitted)?;
    match response.status {
        401 => Err(CommandOutcome::AuthenticationLost),
        200 => response
            .candidates()
            .find_map(|(_, body)| read(&source, &body))
            .ok_or(CommandOutcome::NotSubmitted),
        _ => Err(CommandOutcome::NotSubmitted),
    }
}

fn read(source: &ForwardAddress<'_>, bytes: &[u8]) -> Option<VerifiedForward> {
    let mut response = proto::decode("ListMessagesResponse", bytes).ok()?;
    let Wire::List(messages) = response.take_field_by_number(1)? else {
        return None;
    };
    for entry in messages {
        let Wire::Message(message) = entry else {
            return None;
        };
        let value = proto::fields(message.clone()).ok()?;
        let fields = Fields::new(&value);
        let Some((id, conversation, thread)) = fields.nested(1).as_ref().and_then(message_address)
        else {
            continue;
        };
        if !equivalent(id, source.id)
            || !equivalent(&conversation, source.conversation)
            || !equivalent(thread, source.thread)
            || fields.integer(8).unwrap_or(0) != 0
        {
            continue;
        }
        if fields.integer(28) == Some(2) {
            return None;
        }
        let raw_id = message.get_field_by_number(1)?.into_owned();
        let time = fields.integer(4).or_else(|| fields.integer(3)).unwrap_or(0);
        return Some(VerifiedForward {
            target: proto::build(
                "SendReplyTarget",
                [(1, raw_id), (2, Wire::I64(time)), (4, Wire::I32(2))],
            ),
            snapshot: snapshot(fields),
        });
    }
    None
}

fn snapshot(fields: Fields<'_, '_>) -> Option<Value> {
    let creator = fields.nested(2);
    let event = message_event(fields, false).ok()??;
    let mapped = &event["message"];
    if mapped["isDeleted"] == true {
        return None;
    }
    let empty = || Value::Array(Vec::new());
    let array = |value: &Value| {
        value
            .as_array()
            .map_or_else(empty, |items| Value::Array(items.clone()))
    };
    let mut result = json!({
        "source": {
            "id": mapped["id"], "conversation": mapped["conversationID"], "thread": mapped["threadID"],
            "sender": mapped["sender"], "text": mapped["text"], "createdAt": mapped["createdAt"], "isDeleted": false,
        },
        "attachments": array(&mapped["attachments"]),
        "mentions": array(&mapped["mentions"]),
        "formatting": array(&mapped["content"]["formatting"]),
        "links": array(&mapped["links"]),
    });
    if let Some(emoji) = mapped["content"]["customEmoji"]
        .as_array()
        .filter(|emoji| !emoji.is_empty())
    {
        result["customEmoji"] = json!(emoji);
    }
    if let Some(creator) = creator {
        if let Some(name) = creator
            .text(2)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            result["senderName"] = json!(name.graphemes(true).take(200).collect::<String>());
        }
        if let Some(avatar) = creator.text(3).and_then(web_url::https_avatar) {
            result["senderAvatarURL"] = json!(avatar);
        }
    }
    Some(result)
}
