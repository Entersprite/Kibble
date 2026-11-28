use super::fields::Fields;
use crate::service_wire::{encode, value};
use crate::storage::{
    ColumnValue, Error, MediaCandidate, MediaFacts, MediaOrigin, MediaProjection, MediaTable,
    Storage,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};

struct Source {
    key: Vec<u8>,
    value: Vec<u8>,
    scheme: Option<String>,
}

pub(super) fn rebuild(storage: &mut Storage<'_>, now: f64) -> Result<(), Error> {
    const PAGE_SIZE: i64 = 512;
    for table in [
        MediaTable::Message,
        MediaTable::Member,
        MediaTable::Conversation,
    ] {
        let mut after = None;
        loop {
            let mut ids = Vec::new();
            storage.read_media(
                MediaProjection::IdPage {
                    table,
                    after: after.as_deref(),
                    limit: PAGE_SIZE,
                },
                |mut row| {
                    row.visit(|_, column| {
                        let ColumnValue::Text(id) = column else {
                            return Err(Error::Codec);
                        };
                        ids.push(id.to_vec());
                        Ok(())
                    })
                },
            )?;
            for id in &ids {
                match table {
                    MediaTable::Message => match index_message(storage, id, now) {
                        // Legacy malformed bodies remain stored without media grants.
                        Err(Error::Codec) => storage.remove_message_media(id, false)?,
                        result => result?,
                    },
                    MediaTable::Member => index_profile(storage, id, true, now)?,
                    MediaTable::Conversation => index_profile(storage, id, false, now)?,
                }
            }
            if ids.len() < PAGE_SIZE as usize {
                break;
            }
            after = ids.pop();
        }
    }
    storage.trim_media_catalog()
}

pub(super) fn index_profile(
    storage: &mut Storage<'_>,
    id: &[u8],
    member: bool,
    now: f64,
) -> Result<(), Error> {
    let table = if member {
        MediaTable::Member
    } else {
        MediaTable::Conversation
    };
    let origin = if member {
        MediaOrigin::Member(id)
    } else {
        MediaOrigin::Conversation(id)
    };
    let mut sources = Vec::new();
    storage.read_media(MediaProjection::Row { table, id }, |mut row| {
        row.visit(|name, value| {
            let ColumnValue::Text(bytes) = value else {
                return Ok(());
            };
            match name {
                b"avatarURL" => {
                    let url = core::str::from_utf8(bytes).map_err(|_| Error::Codec)?;
                    sources.extend(remote(Some(url))?);
                }
                b"status" => {
                    if let Some(source) = status_emoji(bytes)? {
                        sources.push(source);
                    }
                }
                _ => {}
            }
            Ok(())
        })
    })?;
    replace(storage, origin, 0.0, now, sources)
}

pub(super) fn index_message(storage: &mut Storage<'_>, id: &[u8], now: f64) -> Result<(), Error> {
    let mut conversation = None;
    let mut created = None;
    let mut sources = Vec::new();
    storage.read_media(
        MediaProjection::Row {
            table: MediaTable::Message,
            id,
        },
        |mut row| {
            row.visit(|name, cell| {
                match (name, cell) {
                    (b"conversationID", ColumnValue::Text(bytes)) => {
                        conversation = Some(bytes.to_vec())
                    }
                    (b"createdAt", ColumnValue::Real(value)) => created = Some(value),
                    (b"createdAt", ColumnValue::Integer(value)) => created = Some(value as f64),
                    (
                        b"attachments" | b"reactions" | b"links" | b"cards",
                        ColumnValue::Text(bytes),
                    ) => {
                        let decoded = decode(bytes)?;
                        add_array_sources(
                            name,
                            decoded.as_array().ok_or(Error::Codec)?,
                            &mut sources,
                        )?;
                    }
                    (b"content", ColumnValue::Text(bytes)) => {
                        content_sources(&decode(bytes)?, &mut sources)?
                    }
                    (b"content", ColumnValue::Null) => {}
                    _ => return Err(Error::Codec),
                }
                Ok(())
            })
        },
    )?;
    match (conversation, created) {
        (Some(conversation), Some(created)) => replace(
            storage,
            MediaOrigin::Message {
                conversation: &conversation,
                id,
            },
            created,
            now,
            sources,
        ),
        (None, None) => storage.remove_message_media(id, false),
        _ => Err(Error::Codec),
    }
}

fn replace(
    storage: &mut Storage<'_>,
    origin: MediaOrigin<'_>,
    created: f64,
    now: f64,
    sources: Vec<Source>,
) -> Result<(), Error> {
    replace_sources(
        storage,
        &MediaFacts {
            origin,
            canonical: true,
            created_at: created,
            expiry: 253_402_300_799.0,
            touched_at: now,
        },
        sources,
    )
}

#[cfg(feature = "service-runtime")]
pub(super) fn index_pins(
    storage: &mut Storage<'_>,
    conversation: &str,
    pins: &Value,
    now: f64,
) -> Result<(), Error> {
    let messages = elements(pins, "messages")?;
    storage.retain_pin_media(
        conversation.as_bytes(),
        messages
            .iter()
            .map(|row| Fields::new(row)?.text("id").map(str::as_bytes)),
    )?;
    for row in messages {
        let fields = Fields::new(row)?;
        let sources = query_message_sources(row)?;
        replace_sources(
            storage,
            &MediaFacts {
                origin: MediaOrigin::PinnedMessage {
                    conversation: conversation.as_bytes(),
                    id: fields.text("id")?.as_bytes(),
                },
                canonical: false,
                created_at: fields.time("createdAt")?.ok_or(Error::Codec)?,
                expiry: now + 900.0,
                touched_at: now,
            },
            sources,
        )?;
    }
    index_query_profiles(storage, pins, now)?;
    storage.trim_media_catalog()
}

#[cfg(feature = "service-runtime")]
pub(super) fn index_query_messages(
    storage: &mut Storage<'_>,
    page: &Value,
    now: f64,
) -> Result<(), Error> {
    for row in elements(page, "messages")? {
        let fields = Fields::new(row)?;
        let id = fields.text("id")?.as_bytes();
        if storage.has_media_origin(MediaTable::Message, id)? {
            continue;
        }
        replace_sources(
            storage,
            &MediaFacts {
                origin: MediaOrigin::Message {
                    conversation: fields.text("conversationID")?.as_bytes(),
                    id,
                },
                canonical: false,
                created_at: fields.time("createdAt")?.ok_or(Error::Codec)?,
                expiry: now + 900.0,
                touched_at: now,
            },
            query_message_sources(row)?,
        )?;
    }
    index_query_profiles(storage, page, now)?;
    storage.trim_media_catalog()
}

#[cfg(feature = "service-runtime")]
fn query_message_sources(row: &Value) -> Result<Vec<Source>, Error> {
    let fields = Fields::new(row)?;
    let mut sources = Vec::new();
    for name in ["attachments", "reactions", "links", "cards"] {
        add_array_sources(name.as_bytes(), elements(row, name)?, &mut sources)?;
    }
    if let Some(content) = fields.value("content") {
        content_sources(content, &mut sources)?;
    }
    Ok(sources)
}

#[cfg(feature = "service-runtime")]
pub(super) fn index_query_conversation(
    storage: &mut Storage<'_>,
    row: &Value,
    now: f64,
) -> Result<(), Error> {
    let fields = Fields::new(row)?;
    if let Some(source) = remote(fields.optional_text("avatarURL")?)? {
        let id = fields.text("id")?.as_bytes();
        replace_sources(
            storage,
            &MediaFacts {
                origin: MediaOrigin::Conversation(id),
                canonical: false,
                created_at: 0.0,
                expiry: now + 900.0,
                touched_at: now,
            },
            std::vec![source],
        )?;
    }
    Ok(())
}

#[cfg(feature = "service-runtime")]
pub(super) fn index_query_profiles(
    storage: &mut Storage<'_>,
    page: &Value,
    now: f64,
) -> Result<(), Error> {
    for row in elements(page, "members")? {
        let fields = Fields::new(row)?;
        if let Some(source) = remote(fields.optional_text("avatarURL")?)? {
            let id = fields.text("id")?.as_bytes();
            let canonical = storage.has_media_origin(MediaTable::Member, id)?;
            replace_sources(
                storage,
                &MediaFacts {
                    origin: MediaOrigin::Member(id),
                    canonical,
                    created_at: 0.0,
                    expiry: now + 900.0,
                    touched_at: now,
                },
                std::vec![source],
            )?;
        }
    }
    Ok(())
}

fn replace_sources(
    storage: &mut Storage<'_>,
    facts: &MediaFacts<'_>,
    sources: Vec<Source>,
) -> Result<(), Error> {
    let sources: BTreeMap<_, _> = sources
        .into_iter()
        .map(|source| (source.key, (source.value, source.scheme)))
        .collect();
    let version = (!sources.is_empty()).then(|| uuid::Uuid::new_v4().to_string());
    storage.replace_media_sources(
        facts,
        sources.iter().map(|(key, (value, scheme))| {
            Ok(MediaCandidate {
                key,
                value,
                new_version: version.as_deref().unwrap_or("").as_bytes(),
                remote_image_scheme: scheme.as_deref().map(str::as_bytes),
            })
        }),
    )
}

fn add_array_sources(
    name: &[u8],
    values: &[Value],
    sources: &mut Vec<Source>,
) -> Result<(), Error> {
    for item in values {
        match name {
            b"attachments" => sources.extend(attachment(item)?),
            b"reactions" => sources.extend(emoji(item.get("customEmoji"))?),
            b"links" => sources.extend(remote(item["preview"]["imageURL"].as_str())?),
            b"cards" => card_sources(item, sources)?,
            _ => return Err(Error::Codec),
        }
    }
    Ok(())
}

fn card_sources(card: &Value, sources: &mut Vec<Source>) -> Result<(), Error> {
    sources.extend(remote(card["header"]["imageURL"].as_str())?);
    for section in elements(card, "sections")? {
        for widget in elements(section, "widgets")? {
            let url = match widget["type"].as_str() {
                Some("image") => widget["image"]["url"].as_str(),
                Some("decorated") => widget["decorated"]["iconURL"].as_str(),
                _ => None,
            };
            sources.extend(remote(url)?);
        }
    }
    Ok(())
}

fn content_sources(content: &Value, sources: &mut Vec<Source>) -> Result<(), Error> {
    for glyph in elements(content, "customEmoji")? {
        sources.extend(emoji(glyph.get("emoji"))?);
    }
    if let Some(forwarded) = content.get("forwarded").filter(|value| !value.is_null()) {
        if !forwarded["source"]["isDeleted"].as_bool().unwrap_or(false) {
            for glyph in elements(forwarded, "customEmoji")? {
                sources.extend(emoji(glyph.get("emoji"))?);
            }
            add_array_sources(b"attachments", elements(forwarded, "attachments")?, sources)?;
            add_array_sources(b"links", elements(forwarded, "links")?, sources)?;
        }
        sources.extend(remote(forwarded["senderAvatarURL"].as_str())?);
    }
    Ok(())
}

fn elements<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .map(|value| value.as_array().map(Vec::as_slice).ok_or(Error::Codec))
        .transpose()
        .map(|array| array.unwrap_or(&[]))
}

fn remote(url: Option<&str>) -> Result<Option<Source>, Error> {
    let Some((url, scheme)) = url
        .and_then(|url| url.split_once(':').map(|(scheme, _)| (url, scheme)))
        .filter(|(_, scheme)| scheme.eq_ignore_ascii_case("https"))
    else {
        return Ok(None);
    };
    Ok(Some(Source {
        key: json_bytes(&json!({"type": "remoteImage", "url": url}))?,
        value: json_bytes(&json!(url))?,
        scheme: Some(scheme.into()),
    }))
}

fn attachment(attachment: &Value) -> Result<Option<Source>, Error> {
    let fields = Fields::new(attachment)?;
    let id = fields.text("id")?;
    fields.text("name")?;
    fields.text("contentType")?;
    if id.is_empty() {
        return Ok(None);
    }
    Ok(Some(Source {
        key: json_bytes(&json!({"type": "attachment", "id": id}))?,
        value: json_bytes(attachment)?,
        scheme: None,
    }))
}

fn emoji(value: Option<&Value>) -> Result<Option<Source>, Error> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let fields = Fields::new(value)?;
    let id = fields.text("id")?;
    if id.is_empty()
        || fields
            .optional_text("imageToken")?
            .is_none_or(|token| token.is_empty())
    {
        return Ok(None);
    }
    Ok(Some(Source {
        key: json_bytes(&json!({"type": "customEmoji", "id": id}))?,
        value: json_bytes(value)?,
        scheme: None,
    }))
}

fn status_emoji(bytes: &[u8]) -> Result<Option<Source>, Error> {
    // Swift tolerates a malformed legacy status when indexing its avatar.
    let Ok(status) = serde_json::from_slice::<Value>(bytes) else {
        return Ok(None);
    };
    let Some(emoji) = status
        .get("customEmoji")
        .and_then(|value| Fields::new(value).ok())
    else {
        return Ok(None);
    };
    let (Ok(id), Ok(token)) = (emoji.text("id"), emoji.text("imageToken")) else {
        return Ok(None);
    };
    if token.is_empty() {
        return Ok(None);
    }
    Ok(Some(Source {
        key: json_bytes(&json!({"type": "customEmoji", "id": id}))?,
        value: json_bytes(&status["customEmoji"])?,
        scheme: None,
    }))
}

fn json_bytes(value: &Value) -> Result<Vec<u8>, Error> {
    encode(value).map_err(|_| Error::Codec)
}

fn decode(bytes: &[u8]) -> Result<Value, Error> {
    value::parse(bytes)
        .and_then(value::payload)
        .map_err(|_| Error::Codec)
}
