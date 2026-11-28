use super::{WIDGET_DATA, text};
use crate::pblite::{Fields, Value as Pb};
use base64::{Engine, engine::general_purpose::STANDARD};
use prost_reflect::{DynamicMessage, Value as Wire, prost::Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};
use unicode_segmentation::UnicodeSegmentation;

use super::super::proto;

const MAX_ACTION: usize = 32_768;
pub(in crate::service_wire::host) const MAX_TOKEN: usize = 65_536;

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Token {
    action: String,
    bot: String,
}

pub(super) struct Action {
    label: String,
    action: DynamicMessage,
    bot: DynamicMessage,
}

impl Action {
    fn token(&self) -> Token {
        Token {
            action: STANDARD.encode(self.action.encode_to_vec()),
            bot: STANDARD.encode(self.bot.encode_to_vec()),
        }
    }

    pub fn view(self) -> Option<Value> {
        let token = STANDARD.encode(serde_json::to_vec(&self.token()).ok()?);
        (token.len() <= MAX_TOKEN).then(|| json!({"id":token,"label":self.label}))
    }
}

#[cfg(any(feature = "service-runtime", test))]
pub(in crate::service_wire::host::provider::google) fn find(
    message: &Fields<'_, '_>,
    token: &str,
) -> Option<(DynamicMessage, DynamicMessage)> {
    if token.is_empty() || token.len() > MAX_TOKEN {
        return None;
    }
    // Old Swift projections encode the same token in sorted JSON, with
    // different slash escaping. Compare its decoded provider data.
    let token: Token = serde_json::from_slice(&STANDARD.decode(token).ok()?).ok()?;
    let action = proto::decode("JAddOnsFormAction", &STANDARD.decode(&token.action).ok()?).ok()?;
    let bot = proto::decode("UserId", &STANDARD.decode(&token.bot).ok()?).ok()?;
    message
        .repeated(15)
        .iter()
        .flat_map(allowed)
        .find(|candidate| candidate.action == action && candidate.bot == bot)
        .map(|found| (found.bot, found.action))
}

pub(super) fn allowed(attachment: &Fields<'_, '_>) -> Vec<Action> {
    let Some(card) = attachment.nested(7) else {
        return Vec::new();
    };
    let Some(user) = attachment
        .nested(5)
        .or_else(|| attachment.nested(6)?.nested(1))
    else {
        return Vec::new();
    };
    let Some(bot) = bot(&user) else {
        return Vec::new();
    };
    let mut collector = Collector::default();
    for section in card.repeated(2) {
        for widget in section.repeated(2) {
            collector.widget(&widget);
        }
    }
    for command in card.repeated(3) {
        collector.click(
            command.nested(2),
            command.text(1).unwrap_or_default().into(),
        );
    }
    if let Some(footer) = card.nested(5) {
        for button in footer.repeated(1) {
            collector.button(&button);
        }
        for field in [2, 3] {
            if let Some(button) = footer.nested(field) {
                collector.text_button(&button);
            }
        }
    }
    if collector.unsupported {
        return Vec::new();
    }
    collector
        .callbacks
        .into_iter()
        .map(|(label, action)| Action {
            label: label.graphemes(true).take(200).collect(),
            action,
            bot: bot.clone(),
        })
        .collect()
}

#[derive(Default)]
struct Collector {
    callbacks: Vec<(String, DynamicMessage)>,
    seen_callbacks: usize,
    unsupported: bool,
}

impl Collector {
    fn click(&mut self, click: Option<Fields<'_, '_>>, label: String) {
        let Some(click) = click else {
            return;
        };
        if click.has_unexpected(&[1, 2, 5, 7, 8])
            || click.values(1).any(|field| field.text().is_none())
            || [2, 5, 7, 8]
                .into_iter()
                .any(|kind| click.values(kind).any(|field| field.array().is_none()))
        {
            self.unsupported = true;
            return;
        }
        let Some((kind, value)) = click.oneof(&[2, 5, 7, 8]) else {
            return;
        };
        if matches!(kind, 7 | 8) {
            self.unsupported = true;
        }
        if kind == 2 {
            let Some(action) = form(&value) else {
                self.unsupported = true;
                return;
            };
            self.seen_callbacks += 1;
            if self.seen_callbacks <= 64
                && [1, 7]
                    .into_iter()
                    .any(|field| value.text(field).is_some_and(|text| !text.is_empty()))
                && action.encoded_len() <= MAX_ACTION
            {
                self.callbacks.push((label, action));
            }
        }
    }

    fn text_button(&mut self, button: &Fields<'_, '_>) {
        if button.boolean(4) != Some(true) {
            self.click(button.nested(2), text_label(button.nested(1)));
        }
    }

    fn button(&mut self, button: &Fields<'_, '_>) {
        match button.oneof(&[1, 2]) {
            Some((1, text)) => self.text_button(&text),
            Some((2, image)) => self.click(
                image.nested(2),
                image
                    .text(3)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("App action")
                    .into(),
            ),
            _ => (),
        }
    }

    fn widget(&mut self, widget: &Fields<'_, '_>) {
        for row in widget.repeated(8) {
            self.button(&row);
        }
        match widget.oneof(WIDGET_DATA) {
            Some((10 | 11 | 12 | 14, _)) => self.unsupported = true,
            Some((13, row)) => {
                self.click(row.nested(5), text_label(row.nested(3)));
                match row.oneof(&[6, 7, 12]) {
                    Some((6, button)) => self.button(&button),
                    Some((7, _)) => self.unsupported = true,
                    _ => (),
                }
            }
            Some((4 | 5, row)) => self.click(row.nested(3), text_label(row.nested(2))),
            Some((9, image)) => self.click(
                image.nested(2),
                image
                    .text(4)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("App action")
                    .into(),
            ),
            _ => (),
        }
    }
}

fn text_label(value: Option<Fields<'_, '_>>) -> String {
    value
        .as_ref()
        .and_then(text::plain)
        .unwrap_or_else(|| "App action".into())
}

fn form(fields: &Fields<'_, '_>) -> Option<DynamicMessage> {
    if fields.has_unexpected(&[1, 3, 4, 5, 6, 7, 8, 9, 10])
        || !repeated(fields, 9)?.is_empty()
        || optional(fields, 8, Pb::integer)?.is_some_and(|value| value != 0)
        || optional(fields, 10, Pb::boolean)? == Some(true)
    {
        return None;
    }
    let mut values = string_fields(fields, &[1, 7])?;
    for field in [5, 8] {
        if let Some(value) = optional(fields, field, Pb::integer)? {
            let value = i32::try_from(value).ok()?;
            if field == 5 && !matches!(value, 0 | 1) {
                return None;
            }
            let wire = if field == 5 {
                Wire::EnumNumber(value)
            } else {
                Wire::I32(value)
            };
            values.push((field as u32, wire));
        }
    }
    for field in [6, 10] {
        if let Some(value) = optional(fields, field, Pb::boolean)? {
            values.push((field as u32, Wire::Bool(value)));
        }
    }
    let deprecated: Vec<_> = repeated(fields, 3)?
        .into_iter()
        .map(|value| Some(Wire::String(value.text()?.into())))
        .collect::<Option<_>>()?;
    let parameters: Vec<_> = repeated(fields, 4)?
        .into_iter()
        .map(|value| {
            value.array()?;
            let fields = Fields::new(value);
            if fields.has_unexpected(&[1, 2]) {
                return None;
            }
            Some(Wire::Message(proto::build(
                "JAddOnsFormAction.ActionParameter",
                string_fields(&fields, &[1, 2])?,
            )))
        })
        .collect::<Option<_>>()?;
    if !deprecated.is_empty() {
        values.push((3, Wire::List(deprecated)));
    }
    if !parameters.is_empty() {
        values.push((4, Wire::List(parameters)));
    }
    Some(proto::build("JAddOnsFormAction", values))
}

fn bot(fields: &Fields<'_, '_>) -> Option<DynamicMessage> {
    if fields.has_unexpected(&[1, 2]) || !(1..=1024).contains(&fields.text(1)?.len()) {
        return None;
    }
    let mut values = string_fields(fields, &[1])?;
    if let Some(kind) = optional(fields, 2, Pb::integer)? {
        if !matches!(kind, 0 | 1) {
            return None;
        }
        values.push((2, Wire::EnumNumber(i32::try_from(kind).ok()?)));
    }
    Some(proto::build("UserId", values))
}

fn string_fields(fields: &Fields<'_, '_>, wanted: &[usize]) -> Option<Vec<(u32, Wire)>> {
    let mut values = Vec::new();
    for &field in wanted {
        if let Some(value) = optional(fields, field, |value| value.text().map(String::from))? {
            values.push((field as u32, Wire::String(value)));
        }
    }
    Some(values)
}

fn optional<'p, 'a, T>(
    fields: &Fields<'p, 'a>,
    number: usize,
    decode: impl Fn(&'p Pb<'a>) -> Option<T>,
) -> Option<Option<T>> {
    let mut result = None;
    for value in fields.values(number) {
        result = Some(decode(value)?);
    }
    Some(result)
}

fn repeated<'p, 'a>(fields: &Fields<'p, 'a>, number: usize) -> Option<Vec<&'p Pb<'a>>> {
    let mut values = Vec::new();
    for field in fields.values(number) {
        values.extend(field.array()?);
    }
    Some(values)
}
