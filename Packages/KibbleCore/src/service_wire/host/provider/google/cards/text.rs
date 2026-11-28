use super::target;
use crate::pblite::Fields;
use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};
use std::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

pub(super) fn rich(fields: &Fields<'_, '_>) -> Option<Value> {
    let elements = fields.repeated(2);
    let mut runs = if elements.is_empty() {
        vec![json!({"text":strip_markup(fields.text(1).unwrap_or_default())})]
    } else {
        elements.iter().filter_map(run).collect::<Vec<_>>()
    };
    runs.retain(|run| run["text"].as_str().is_some_and(|text| !text.is_empty()));
    (!runs.is_empty()).then(|| json!({"runs":runs}))
}

pub(super) fn plain(fields: &Fields<'_, '_>) -> Option<String> {
    let rich = rich(fields)?;
    Some(
        rich["runs"]
            .as_array()?
            .iter()
            .filter_map(|run| run["text"].as_str())
            .collect(),
    )
}

fn run(fields: &Fields<'_, '_>) -> Option<Value> {
    let (kind, fields) = fields.oneof(&[1, 2])?;
    if kind == 2 {
        let raw = fields.text(1).unwrap_or_default();
        let text = fields
            .text(2)
            .filter(|text| !text.is_empty())
            .unwrap_or(raw);
        let mut run = json!({"text":text});
        if let Some(url) = target(raw) {
            run["link"] = json!(url);
        }
        return Some(run);
    }
    let styles: Vec<_> = fields
        .values(2)
        .filter_map(|value| value.array())
        .flatten()
        .filter_map(|value| value.integer())
        .collect();
    let mut text = fields
        .nested(4)
        .as_ref()
        .and_then(date)
        .unwrap_or_else(|| fields.text(1).unwrap_or_default().into());
    if styles.contains(&6) {
        text = text.to_uppercase();
    }
    if styles.contains(&5) {
        text.insert(0, '\n');
    }
    let mut run = json!({"text":text});
    for (condition, flag) in [
        (styles.contains(&1) || fields.integer(5) == Some(3), "bold"),
        (styles.contains(&2), "italic"),
        (styles.contains(&3), "underline"),
        (styles.contains(&4), "strikethrough"),
    ] {
        if condition {
            run[flag] = json!(true);
        }
    }
    Some(run)
}

fn date(fields: &Fields<'_, '_>) -> Option<String> {
    let milliseconds = fields.integer(1).unwrap_or_default();
    if !(-62_135_596_800_000..253_402_300_800_000).contains(&milliseconds) {
        return None;
    }
    let utc = DateTime::from_timestamp_millis(milliseconds)?;
    let offset = fields
        .integer(2)
        .and_then(|value| i32::try_from(value).ok())
        .and_then(|value| value.checked_mul(60))
        .and_then(FixedOffset::east_opt)
        .unwrap_or_else(|| FixedOffset::east_opt(0).expect("UTC offset"));
    let local = utc.with_timezone(&offset);
    if fields.boolean(3) == Some(true) {
        return Some(local.format("%b %-d, %Y").to_string());
    }
    Some(format!(
        "{} {}",
        local.format("%b %-d, %Y"),
        local.format("%H:%M %:z")
    ))
}

fn strip_markup(raw: &str) -> String {
    let mut text = String::new();
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('<') {
        text.push_str(before);
        let Some((tag, after)) = after.split_once('>') else {
            text.push('<');
            text.push_str(after);
            rest = "";
            break;
        };
        if tag
            .trim_end_matches(|unit: char| unit == '/' || unit.is_whitespace())
            .eq_ignore_ascii_case("br")
        {
            text.push('\n');
        }
        rest = after;
    }
    text.push_str(rest);
    for (entity, decoded) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ] {
        text = text.replace(entity, decoded);
    }
    text
}
