use super::{ProviderIngressError, call_message, message_reference};
use crate::{
    pblite::{Fields, Value},
    service_wire::host::records::equivalent,
};
use core::cell::OnceCell;
use serde_json::{Map, Value as Json, json};
use std::{format, string::String, vec, vec::Vec};
use unicode_segmentation::UnicodeSegmentation;

pub(super) const ANNOTATION_METADATA: &[usize] = &[4, 5, 6, 7, 8, 10, 11, 12, 14, 15, 16, 26];
pub(super) const INT32: core::ops::RangeInclusive<i64> = i32::MIN as i64..=i32::MAX as i64;

#[derive(Default)]
pub(super) struct AnnotationContent<'p, 'a> {
    pub attachments: Vec<Json>,
    pub mentions: Vec<Json>,
    pub formatting: Vec<Json>,
    pub custom_emoji: Vec<Json>,
    pub pin: Option<(&'static str, Option<&'p str>)>,
    call: Option<Fields<'p, 'a>>,
}

pub(super) fn enrich(
    message: &Fields<'_, '_>,
    text: &str,
    conversation: &str,
    deleted_at: i64,
    search_hit: bool,
    mapped: &mut Json,
) -> Result<(), ProviderIngressError> {
    if deleted_at == 0 {
        let cards = super::cards::messages(message);
        if !cards.is_empty() {
            mapped["cards"] = json!(cards);
        }
    }
    let annotations =
        annotation_content(&message.repeated(11), text, deleted_at != 0, !search_hit)?;
    mapped["attachments"] = json!(annotations.attachments);
    mapped["reactions"] = json!(reactions(message));
    if !annotations.mentions.is_empty() {
        mapped["mentions"] = json!(annotations.mentions);
    }
    if let Some((activity, actor)) = annotations.pin {
        mapped["activity"] = json!(activity);
        if let Some(actor) = actor {
            mapped["sender"] = json!(actor);
        }
    }
    if let Some(call) = annotations.call {
        call_message::apply(&call, mapped)?;
    }
    if deleted_at == 0 {
        let mut content = Map::new();
        if !annotations.formatting.is_empty() {
            content.insert("formatting".into(), json!(annotations.formatting));
        }
        if !annotations.custom_emoji.is_empty() {
            content.insert("customEmoji".into(), json!(annotations.custom_emoji));
        }
        if let Some(reference) = message.nested(37) {
            if let Some((key, value)) = message_reference::decode(&reference, conversation)? {
                content.insert(key.into(), value);
            }
        }
        if !content.is_empty() {
            mapped["content"] = Json::Object(content);
        }
    }
    Ok(())
}

pub(super) fn annotation_content<'p, 'a>(
    annotations: &[Fields<'p, 'a>],
    text: &str,
    deleted: bool,
    include_links: bool,
) -> Result<AnnotationContent<'p, 'a>, ProviderIngressError> {
    let boundaries = OnceCell::new();
    let mut result = AnnotationContent::default();
    for annotation in annotations {
        let Some((field, metadata)) = annotation.oneof(ANNOTATION_METADATA) else {
            continue;
        };
        match field {
            4 | 6 | 7 if include_links => return Err(ProviderIngressError::UnsupportedEvent),
            16 if annotation_type(annotation) == Some(17)
                && metadata.integer_in(1, INT32) == Some(1)
                && result.call.is_none() =>
            {
                result.call = metadata.nested(6);
            }
            5 if annotation_type(annotation) == Some(6) => {
                result.mentions.extend(mention(annotation, &metadata));
            }
            8 if !deleted => result.formatting.extend(format(annotation, &metadata, || {
                boundaries.get_or_init(|| Utf16Text::new(text))
            })),
            10 => result.attachments.extend(attachment(&metadata)),
            14 if result.pin.is_none() => result.pin = pin(&metadata),
            26 if !deleted && annotation_type(annotation) == Some(25) => {
                result
                    .custom_emoji
                    .extend(inline_emoji(annotation, &metadata, || {
                        boundaries.get_or_init(|| Utf16Text::new(text))
                    }));
            }
            _ => {}
        }
    }
    Ok(result)
}

fn annotation_type(annotation: &Fields<'_, '_>) -> Option<i64> {
    annotation
        .values(1)
        .rev()
        .filter_map(Value::integer)
        .find(|kind| matches!(kind, 0..=25 | 28))
}

pub(super) fn needs_forward_read(message: &Fields<'_, '_>) -> bool {
    message.nested(37).is_none()
        && message.integer_in(28, 0..=2) != Some(2)
        && message
            .repeated(11)
            .iter()
            .any(|annotation| annotation_type(annotation) == Some(28))
}

fn attachment(metadata: &Fields<'_, '_>) -> Option<Json> {
    let token = metadata.text(1).filter(|value| !value.is_empty())?;
    let mut attachment = json!({
        "id":token,
        "name":metadata.text(3).unwrap_or_default(),
        "contentType":metadata.text(4).unwrap_or_default()
    });
    if let Some(dimensions) = metadata.nested(5) {
        let width = dimensions.integer_in(1, 1..=i32::MAX.into());
        let height = dimensions.integer_in(2, 1..=i32::MAX.into());
        if let (Some(width), Some(height)) = (width, height) {
            attachment["width"] = json!(width);
            attachment["height"] = json!(height);
        }
    }
    Some(attachment)
}

fn mention(annotation: &Fields<'_, '_>, metadata: &Fields<'_, '_>) -> Option<Json> {
    let kind = metadata.integer_in(2, 0..=6)?;
    let start = annotation.integer_in(2, INT32)?;
    let length = annotation.integer_in(3, INT32)?;
    let target = match kind {
        4 => json!({"type":"all"}),
        1 | 3 | 6 => {
            let user = metadata
                .nested(1)?
                .text(1)
                .filter(|value| !value.is_empty())?;
            json!({"type":"user","id":user})
        }
        _ => return None,
    };
    let mut mention = json!({"target":target,"start":start,"length":length});
    match kind {
        1 => mention["mode"] = json!("invite"),
        6 => mention["mode"] = json!("withoutAdding"),
        _ => {}
    }
    Some(mention)
}

fn format<'a>(
    annotation: &Fields<'_, '_>,
    metadata: &Fields<'_, '_>,
    boundaries: impl FnOnce() -> &'a Utf16Text<'a>,
) -> Option<Json> {
    let (start, length) = span(annotation);
    boundaries().slice(start, length)?;
    let kind = metadata.integer_in(1, 0..=12).unwrap_or_default();
    let style = match kind {
        1 => "bold",
        2 => "italic",
        3 => "strikethrough",
        4 | 5 => "code",
        7 => "codeBlock",
        8 => "underline",
        10 => "bulletList",
        11 => "bulletItem",
        _ => {
            return Some(
                json!({"style":format!("providerFormat.{kind}"),"start":start,"length":length}),
            );
        }
    };
    Some(json!({"style":style,"start":start,"length":length}))
}

fn inline_emoji<'a>(
    annotation: &Fields<'_, '_>,
    metadata: &Fields<'_, '_>,
    boundaries: impl FnOnce() -> &'a Utf16Text<'a>,
) -> Option<Json> {
    let emoji = Emoji::new(&metadata.nested(1)?)?;
    if emoji.shortcode.is_empty() {
        return None;
    }
    let (start, length) = span(annotation);
    let fallback = boundaries().slice(start, length)?;
    equivalent(fallback, &emoji.display())
        .then(|| json!({"emoji":emoji.value(true),"start":start,"length":length}))
}

fn span(annotation: &Fields<'_, '_>) -> (i64, i64) {
    (
        annotation.integer_in(2, INT32).unwrap_or_default(),
        annotation.integer_in(3, INT32).unwrap_or_default(),
    )
}

pub(super) struct Utf16Text<'a> {
    text: &'a str,
    boundaries: Vec<(usize, usize)>,
}

impl<'a> Utf16Text<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        let mut boundaries = vec![(0, 0)];
        let mut units = 0;
        for (byte, grapheme) in text.grapheme_indices(true) {
            units += grapheme.encode_utf16().count();
            boundaries.push((units, byte + grapheme.len()));
        }
        Self { text, boundaries }
    }

    pub(super) fn slice(&self, start: i64, length: i64) -> Option<&'a str> {
        if length <= 0 {
            return None;
        }
        let end = usize::try_from(start.checked_add(length)?).ok()?;
        let start = self.byte(usize::try_from(start).ok()?)?;
        self.text.get(start..self.byte(end)?)
    }

    fn byte(&self, offset: usize) -> Option<usize> {
        let index = self
            .boundaries
            .binary_search_by_key(&offset, |&(units, _)| units)
            .ok()?;
        Some(self.boundaries[index].1)
    }
}

pub(super) struct Emoji<'p> {
    id: &'p str,
    pub(super) shortcode: &'p str,
    token: Option<&'p str>,
}

impl<'p> Emoji<'p> {
    pub(super) fn new(source: &Fields<'p, '_>) -> Option<Self> {
        Some(Self {
            id: source.text(1).filter(|value| !value.is_empty())?,
            shortcode: source.text(3).unwrap_or_default(),
            token: source.text(9),
        })
    }

    pub(super) fn value(&self, keep_empty_token: bool) -> Json {
        let mut value = json!({"id":self.id,"shortcode":self.shortcode});
        if let Some(token) = self
            .token
            .filter(|token| keep_empty_token || !token.is_empty())
        {
            value["imageToken"] = json!(token);
        }
        value
    }

    fn display(&self) -> String {
        let mut graphemes = self.shortcode.graphemes(true);
        if graphemes.next() == Some(":") && graphemes.next_back() == Some(":") {
            self.shortcode.into()
        } else {
            format!(":{}:", self.shortcode)
        }
    }
}

pub(super) fn reactions(message: &Fields<'_, '_>) -> Vec<Json> {
    message.repeated(21).iter().filter_map(reaction).collect()
}

fn reaction(wire: &Fields<'_, '_>) -> Option<Json> {
    let count = wire.integer_in(2, 1..=i32::MAX.into())?;
    let includes_me = wire.boolean(3).unwrap_or_default();
    let emoji = wire.nested(1)?;
    if let Some(custom) = emoji.nested(2) {
        let custom = Emoji::new(&custom)?;
        Some(json!({
            "emoji":custom.display(),"count":count,"includesMe":includes_me,
            "customEmoji":custom.value(false)
        }))
    } else {
        let unicode = emoji.text(1).filter(|value| !value.is_empty())?;
        Some(json!({"emoji":unicode,"count":count,"includesMe":includes_me}))
    }
}

fn pin<'p>(update: &Fields<'p, '_>) -> Option<(&'static str, Option<&'p str>)> {
    let action = update.nested(9)?;
    let activity = match (action.integer_in(1, INT32), action.integer_in(2, INT32)) {
        (Some(1), Some(1)) => "pinnedMessage",
        (Some(1), Some(2)) => "pinnedResource",
        _ => return None,
    };
    let actor = update
        .nested(4)
        .and_then(|profile| profile.nested(1))
        .and_then(|user| user.text(1))
        .filter(|value| !value.is_empty());
    Some((activity, actor))
}
