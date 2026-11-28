use super::{Nonempty, WriteContext, identifier, proto};
use crate::service_wire::{
    host::{
        provider::{fields::Fields, google::rich_message::Utf16Text},
        records::equivalent,
    },
    parse_deadline,
};
use prost_reflect::{DynamicMessage, Value as Wire};
use serde_json::Value;
use std::{collections::BTreeMap, format, string::String, vec, vec::Vec};

const MAX_CONTENT_SPANS: usize = 1024;

pub(super) fn annotations(
    command: Fields<'_>,
    text: &str,
    context: &WriteContext,
    sending: bool,
) -> Option<Vec<Wire>> {
    compose(command, text, context, sending, sending)
}

#[cfg(feature = "service-runtime")]
pub(super) fn draft_annotations(
    body: Fields<'_>,
    text: &str,
    context: &WriteContext,
) -> Option<Vec<Wire>> {
    valid_mentions(body, text)?;
    compose(body, text, context, false, true)
}

#[cfg(feature = "service-runtime")]
pub(super) fn valid_mentions(body: Fields<'_>, text: &str) -> Option<()> {
    let utf16 = Utf16Text::new(text);
    for value in array(body, "mentions")? {
        let mention = Fields::new(value).ok()?;
        let target = mention.object("target").ok()?;
        if !matches!(target.text("type").ok()?, "all" | "user")
            || !matches!(
                mention.optional_text("mode").ok()?,
                None | Some("mention" | "invite" | "withoutAdding")
            )
        {
            return None;
        }
        let (start, length) = span(mention)?;
        utf16.slice(start.into(), length.into())?;
    }
    Some(())
}

fn compose(
    command: Fields<'_>,
    text: &str,
    context: &WriteContext,
    include_files: bool,
    use_mention_modes: bool,
) -> Option<Vec<Wire>> {
    let mut output = Vec::new();
    if include_files {
        for file in array(command, "attachments")? {
            let file = Fields::new(file).ok()?;
            let id = file.text("id").ok()?;
            let metadata = match context.uploads.get(id) {
                Some(metadata) => metadata.clone(),
                None => upload(file)?,
            };
            output.push(Wire::Message(proto::build(
                "Annotation",
                [
                    (1, Wire::EnumNumber(13)),
                    (10, Wire::Message(metadata)),
                    (20, Wire::EnumNumber(1)),
                ],
            )));
        }
    }
    for value in array(command, "mentions")? {
        if let Some(annotation) =
            mention(Fields::new(value).ok()?, &context.emails, use_mention_modes)?
        {
            output.push(Wire::Message(annotation));
        }
    }
    let Some(content) = command.value("content") else {
        return Some(output);
    };
    let content = Fields::new(content).ok()?;
    if content.value("forwarded").is_some()
        || (!include_files && content.value("forwardSource").is_some())
    {
        return None;
    }
    let formats = array(content, "formatting")?;
    let emojis = array(content, "customEmoji")?;
    if formats.len() > MAX_CONTENT_SPANS || emojis.len() > MAX_CONTENT_SPANS {
        return None;
    }
    if formats.is_empty() && emojis.is_empty() {
        return Some(output);
    }

    let utf16 = Utf16Text::new(text);
    for format in formats {
        let format = Fields::new(format).ok()?;
        let (start, length) = span(format)?;
        utf16.slice(start.into(), length.into())?;
        let style = match format.text("style").ok()? {
            "bold" => 1,
            "italic" => 2,
            "strikethrough" => 3,
            "code" => 4,
            "codeBlock" => 7,
            "underline" => 8,
            "bulletList" => 10,
            "bulletItem" => 11,
            _ => return None,
        };
        output.push(Wire::Message(annotation(
            8,
            start,
            length,
            8,
            proto::build("FormatMetadata", [(1, Wire::EnumNumber(style))]),
            false,
        )));
    }
    let mut spans = Vec::new();
    for value in emojis {
        let span_fields = Fields::new(value).ok()?;
        let (start, length) = span(span_fields)?;
        let emoji = span_fields.object("emoji").ok()?;
        let id = emoji.text("id").ok()?.nonempty()?;
        let shortcode = emoji.text("shortcode").ok()?.nonempty()?;
        let display =
            if shortcode.starts_with(':') && shortcode.ends_with(':') && shortcode.len() >= 2 {
                shortcode.into()
            } else {
                format!(":{shortcode}:")
            };
        if !equivalent(utf16.slice(start.into(), length.into())?, &display) {
            return None;
        }
        spans.push((start, start.checked_add(length)?));
        let custom = proto::build(
            "CustomEmoji",
            [
                (1, Wire::String(id.into())),
                (3, Wire::String(shortcode.into())),
            ],
        );
        let metadata = proto::build("CustomEmojiMetadata", [(1, Wire::Message(custom))]);
        output.push(Wire::Message(annotation(
            25, start, length, 26, metadata, true,
        )));
    }
    spans.sort_unstable();
    if spans.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return None;
    }
    Some(output)
}

pub(super) fn quote(command: Fields<'_>, conversation: &str) -> Option<Option<DynamicMessage>> {
    let Some(content) = command.value("content") else {
        return Some(None);
    };
    let content = Fields::new(content).ok()?;
    let Some(quote) = content.value("quote") else {
        return Some(None);
    };
    let quote = Fields::new(quote).ok()?;
    if !equivalent(conversation, quote.text("conversation").ok()?)
        || quote.boolean("isDeleted").ok()? == Some(true)
    {
        return None;
    }
    let address = identifier(
        conversation,
        quote.text("thread").ok()?,
        quote.text("id").ok()?,
    )?;
    let created = parse_deadline(quote.text("createdAt").ok()?)
        .ok()?
        .timestamp_micros();
    Some(Some(proto::build(
        "SendReplyTarget",
        [(1, Wire::Message(address)), (2, Wire::I64(created))],
    )))
}

fn mention(
    fields: Fields<'_>,
    emails: &BTreeMap<String, String>,
    sending: bool,
) -> Option<Option<DynamicMessage>> {
    let target = fields.object("target").ok()?;
    let mut values = Vec::new();
    let kind = match target.text("type").ok()? {
        "all" => 4,
        "user" => {
            let id = target.text("id").ok()?.nonempty()?;
            let user = proto::build("UserId", [(1, Wire::String(id.into()))]);
            if let Some(email) = emails.get(id) {
                let invitee = proto::build(
                    "InviteeInfo",
                    [
                        (1, Wire::Message(user.clone())),
                        (2, Wire::String(email.clone())),
                    ],
                );
                values.push((3, Wire::Message(invitee)));
            }
            values.push((1, Wire::Message(user)));
            match fields.optional_text("mode").ok()? {
                Some("invite") if sending => 1,
                Some("withoutAdding") if sending => 6,
                _ => 3,
            }
        }
        _ => return Some(None),
    };
    values.push((2, Wire::EnumNumber(kind)));
    let (start, length) = span(fields)?;
    Some(Some(annotation(
        6,
        start,
        length,
        5,
        proto::build("UserMentionMetadata", values),
        false,
    )))
}

fn upload(fields: Fields<'_>) -> Option<DynamicMessage> {
    let mut metadata = vec![
        (1, Wire::String(fields.text("id").ok()?.nonempty()?.into())),
        (3, Wire::String(fields.text("name").ok()?.into())),
        (4, Wire::String(fields.text("contentType").ok()?.into())),
    ];
    if let (Some(width), Some(height)) = (
        fields.integer("width").ok()?,
        fields.integer("height").ok()?,
    ) {
        let clamped = |value: i64| value.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
        let dimensions = proto::build(
            "Dimension",
            [
                (1, Wire::I32(clamped(width))),
                (2, Wire::I32(clamped(height))),
            ],
        );
        metadata.push((5, Wire::Message(dimensions)));
    }
    Some(proto::build("UploadMetadata", metadata))
}

fn span(fields: Fields<'_>) -> Option<(i32, i32)> {
    let start = i32::try_from(fields.integer("start").ok()??).ok()?;
    let length = i32::try_from(fields.integer("length").ok()??).ok()?;
    (start >= 0 && length > 0).then_some((start, length))
}

fn array<'a>(fields: Fields<'a>, key: &str) -> Option<&'a [Value]> {
    fields
        .value(key)
        .map_or(Some(&[]), |value| value.as_array().map(Vec::as_slice))
}

fn annotation(
    kind: i32,
    start: i32,
    length: i32,
    field: u32,
    metadata: DynamicMessage,
    render: bool,
) -> DynamicMessage {
    proto::build(
        "Annotation",
        [
            (1, Wire::EnumNumber(kind)),
            (2, Wire::I32(start)),
            (3, Wire::I32(length)),
            (field, Wire::Message(metadata)),
        ]
        .into_iter()
        .chain(render.then_some((20, Wire::EnumNumber(1)))),
    )
}
