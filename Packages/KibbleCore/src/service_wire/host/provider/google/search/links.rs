use super::super::rich_message::ANNOTATION_METADATA;
use crate::pblite::Fields;
use reqwest::Url;
use serde_json::{Value, json};
use std::{format, vec::Vec};

pub(super) fn map(annotations: &[Fields<'_, '_>], text: &str) -> Vec<Value> {
    let units = text.encode_utf16().count();
    let mut links: Vec<_> = annotations
        .iter()
        .filter_map(|annotation| {
            let (field, metadata) = annotation.oneof(ANNOTATION_METADATA)?;
            (field == 7)
                .then(|| annotated_url(annotation, &metadata, units))
                .flatten()
        })
        .collect();
    add_addresses_in_text(&mut links, text);
    for annotation in annotations {
        if annotation.integer(20) == Some(3) {
            continue;
        }
        let Some((field, metadata)) = annotation.oneof(ANNOTATION_METADATA) else {
            continue;
        };
        let embed = match field {
            4 => document(&metadata),
            6 => video(&metadata),
            _ => None,
        };
        if let Some(embed) = embed {
            merge_embed(&mut links, embed);
        }
    }
    links
}

fn annotated_url(
    annotation: &Fields<'_, '_>,
    metadata: &Fields<'_, '_>,
    units: usize,
) -> Option<Value> {
    let url = web_url(metadata.nested(7)?.text(3)?)?;
    let span = annotation
        .integer(2)
        .zip(annotation.integer(3))
        .filter(|&(start, length)| {
            start >= 0
                && length > 0
                && start
                    .checked_add(length)
                    .is_some_and(|end| end as u64 <= units as u64)
        });
    let hidden = metadata.boolean(9) == Some(true);
    if span.is_none() && hidden {
        return None;
    }
    let preview = if hidden {
        None
    } else {
        let title = metadata.text(1).unwrap_or_default().trim();
        let image = metadata
            .text(3)
            .and_then(https)
            .or_else(|| (span.is_none() && picture_file(&url)).then(|| url.clone()));
        if title.is_empty() && image.is_none() {
            None
        } else {
            Some(object(json!({
                "title": title, "snippet": nonempty(metadata.text(2)),
                "imageURL": image.as_ref().map(Url::as_str),
                "imageWidth": dimension(metadata, 11, 5),
                "imageHeight": dimension(metadata, 10, 4),
                "domain": nonempty(metadata.text(8)),
            })))
        }
    };
    Some(link(&url, span, preview))
}

fn document(metadata: &Fields<'_, '_>) -> Option<Value> {
    if metadata.boolean(9) == Some(true) {
        return None;
    }
    let url = metadata
        .text(16)
        .and_then(web_url)
        .or_else(|| metadata.nested(18)?.text(4).and_then(web_url))
        .or_else(|| {
            let id = metadata.text(1).filter(|id| !id.is_empty())?;
            if metadata.boolean(10) == Some(true) {
                return None;
            }
            let mut url = web_url("https://drive.google.com/open")?;
            url.query_pairs_mut().append_pair("id", id);
            Some(url)
        })?;
    let image = metadata.text(3).and_then(https);
    let preview = object(json!({
        "title": metadata.text(2).filter(|value| !value.is_empty()).unwrap_or("Document"),
        "imageURL": image.as_ref().map(Url::as_str),
        "imageWidth": metadata.integer(7).filter(|value| *value > 0),
        "imageHeight": metadata.integer(8).filter(|value| *value > 0),
        "domain": url.host_str(),
        "presentation": "document",
    }));
    Some(link(&url, None, Some(preview)))
}

fn video(metadata: &Fields<'_, '_>) -> Option<Value> {
    let id = metadata
        .text(1)
        .filter(|id| id.len() == 11 && valid_identifier(id))?;
    let url = web_url(&format!("https://www.youtube.com/watch?v={id}"))?;
    let preview = json!({
        "title":"Video", "domain":url.host_str(), "presentation":"video",
        "playbackURL": format!("https://www.youtube-nocookie.com/embed/{id}")
    });
    Some(link(&url, None, Some(preview)))
}

fn merge_embed(links: &mut Vec<Value>, mut embed: Value) {
    let Some(url) = embed["url"].as_str().and_then(web_url) else {
        return;
    };
    let video = (embed["preview"]["presentation"] == "video")
        .then(|| video_id(&url))
        .flatten();
    let matching = links.iter_mut().find(|entry| {
        entry["url"] == embed["url"]
            || video.as_ref().is_some_and(|id| {
                entry["url"]
                    .as_str()
                    .and_then(web_url)
                    .and_then(|url| video_id(&url))
                    .as_ref()
                    == Some(id)
            })
    });
    let Some(entry) = matching else {
        links.push(embed);
        return;
    };
    let preview = &mut entry["preview"];
    let mut embedded = embed["preview"].take();
    if !preview.is_object() {
        *preview = embedded;
        return;
    }
    preview["presentation"] = embedded["presentation"].take();
    preview["playbackURL"] = embedded["playbackURL"].take();
    if preview["imageURL"].is_null() {
        preview["imageURL"] = embedded["imageURL"].take();
    }
    *preview = object(preview.take());
}

fn video_id(url: &Url) -> Option<std::string::String> {
    let host = url.host_str()?;
    let mut path = url.path_segments()?;
    let first = path.next()?;
    if host == "youtu.be" {
        return Some(first.into());
    }
    if !matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        return None;
    }
    match first {
        "watch" => url
            .query_pairs()
            .find(|(key, _)| key == "v")
            .map(|(_, value)| value.into_owned()),
        "embed" | "shorts" | "live" => path.next().map(Into::into),
        _ => None,
    }
}

fn message_address(url: &Url) -> Option<Value> {
    if url.scheme() != "https"
        || url.host_str() != Some("chat.google.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let paths: Vec<_> = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    let paths = match paths.as_slice() {
        ["u", account, rest @ ..] if account.parse::<i64>().is_ok() => rest,
        rest => rest,
    };
    let (kind, ids) = paths.split_first()?;
    if !matches!(ids.len(), 1 | 3) || !ids.iter().all(|id| valid_identifier(id)) {
        return None;
    }
    let prefix = match *kind {
        "room" => "space",
        "dm" => "dm",
        _ => return None,
    };
    Some(object(json!({
        "conversation":format!("{prefix}/{}", ids[0]),
        "thread":ids.get(1), "message":ids.get(2)
    })))
}

fn add_addresses_in_text(links: &mut Vec<Value>, text: &str) {
    let mut scanned = 0;
    let mut units = 0;
    for (offset, _) in text
        .to_ascii_lowercase()
        .match_indices("https://chat.google.com/")
    {
        if offset < scanned {
            continue;
        }
        let tail = &text[offset..];
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>'))
            .unwrap_or(tail.len());
        let start = units + text[scanned..offset].encode_utf16().count();
        scanned = offset + end;
        units = start + tail[..end].encode_utf16().count();
        let raw = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        let Some(url) = web_url(raw) else { continue };
        if message_address(&url).is_none() {
            continue;
        }
        let start = start as i64;
        let length = raw.encode_utf16().count() as i64;
        if !links
            .iter()
            .any(|entry| entry["start"] == start && entry["length"] == length)
        {
            links.push(link(&url, Some((start, length)), None));
        }
    }
}

fn link(url: &Url, span: Option<(i64, i64)>, preview: Option<Value>) -> Value {
    object(json!({
        "url":url.as_str(), "start":span.map(|(start, _)| start),
        "length":span.map(|(_, length)| length), "preview":preview,
        "messageAddress":message_address(url),
    }))
}

fn object(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    value
}

fn web_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then_some(url)
}

fn https(raw: &str) -> Option<Url> {
    web_url(raw).filter(|url| url.scheme() == "https")
}

fn picture_file(url: &Url) -> bool {
    url.scheme() == "https"
        && url.path().rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "gif" | "png" | "jpg" | "jpeg" | "webp"
            )
        })
}

fn dimension(metadata: &Fields<'_, '_>, integer: usize, text: usize) -> Option<i64> {
    metadata
        .integer_in(integer, 1..=i64::from(i32::MAX))
        .or_else(|| {
            metadata
                .text(text)?
                .parse::<i64>()
                .ok()
                .filter(|value| *value > 0)
        })
}

fn nonempty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|value| !value.is_empty())
}

fn valid_identifier(value: &str) -> bool {
    (1..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
