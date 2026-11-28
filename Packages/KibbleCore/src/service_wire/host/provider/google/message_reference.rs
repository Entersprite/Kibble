use super::{
    ProviderIngressError, conversation_id, has_chat_link, message_address, message_topic, micros,
    rich_message::{INT32, annotation_content},
    web_url,
};
use crate::{pblite::Fields, service_wire::host::records::equivalent, storage::Error};
use serde_json::{Value as Json, json};
use std::string::String;
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn decode(
    reference: &Fields<'_, '_>,
    conversation: &str,
) -> Result<Option<(&'static str, Json)>, ProviderIngressError> {
    let kind = reference.integer_in(15, INT32).unwrap_or_default();
    let identifier = reference.nested(1);
    let source_group = identifier
        .as_ref()
        .and_then(message_topic)
        .and_then(|topic| topic.nested(3))
        .and_then(|group| conversation_id(&group));
    let is_forward = kind == 2
        || (kind == 0 && source_group.is_some_and(|group| !equivalent(&group, conversation)));
    let address = identifier.as_ref().and_then(message_address);
    if !is_forward && (address.is_none() || !matches!(kind, 0 | 1)) {
        return Ok(None);
    }

    let (id, from_conversation, thread) = address.unwrap_or_default();
    let author = [reference.nested(5), reference.nested(12)];
    let sender = [
        author[0].as_ref().and_then(profile_id),
        reference.nested(4).and_then(|id| id.text(1)),
        author[1].as_ref().and_then(profile_id),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let deleted = reference.integer_in(3, INT32) == Some(2);
    let text = reference.text(6).unwrap_or_default();
    let created = reference.integer(2).unwrap_or_default();
    let created = if is_forward {
        reference.integer(13).unwrap_or(created)
    } else {
        created
    };
    let date = micros(created).ok_or(Error::Codec)?;
    let mut source = json!({
        "id":id, "conversation":from_conversation, "thread":thread, "sender":sender,
        "text":"", "createdAt":date, "isDeleted":deleted
    });

    if !is_forward {
        if !deleted {
            source["text"] = json!(text.graphemes(true).take(2000).collect::<String>());
        }
        return Ok(Some(("quote", source)));
    }

    if !deleted && has_chat_link(text) {
        return Err(ProviderIngressError::UnsupportedEvent);
    }
    let content = annotation_content(&reference.repeated(7), text, deleted, !deleted)?;
    if let Some((_, Some(actor))) = content.pin {
        source["sender"] = json!(actor);
    }
    if !deleted {
        source["text"] = json!(text);
    }
    let attachments = if deleted {
        Json::Array(Default::default())
    } else {
        json!(content.attachments)
    };
    let mut forwarded = json!({
        "source":source, "mentions":content.mentions, "formatting":content.formatting,
        "attachments":attachments, "links":[]
    });
    if !content.custom_emoji.is_empty() {
        forwarded["customEmoji"] = json!(content.custom_emoji);
    }
    if let Some(name) = author
        .iter()
        .flatten()
        .filter_map(|profile| profile.text(2))
        .map(|name| name.trim_matches(|c: char| c.is_whitespace() || c == '\u{200b}'))
        .find(|value| !value.is_empty())
    {
        forwarded["senderName"] = json!(name.graphemes(true).take(200).collect::<String>());
    }
    if let Some(avatar) = author
        .iter()
        .flatten()
        .filter_map(|profile| profile.text(3))
        .find_map(web_url::https_avatar)
    {
        forwarded["senderAvatarURL"] = json!(avatar);
    }
    Ok(Some(("forwarded", forwarded)))
}

fn profile_id<'p>(profile: &Fields<'p, '_>) -> Option<&'p str> {
    profile.nested(1)?.text(1)
}
