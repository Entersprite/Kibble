use super::{activity, conversation_id, micros, proto, web_url::https_avatar};
#[cfg(feature = "service-runtime")]
use crate::service_wire::host::records::equivalent;
use crate::{
    pblite::Fields,
    protobuf::read_field,
    provider_batch::{self, Checkpoints},
    service_wire::host::records::identity,
    storage::{Error, Storage},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    vec::Vec,
};

pub(super) struct Directory {
    pub user: i64,
    pub groups: BTreeMap<String, i64>,
    pub skipped: usize,
    rows: Rows,
    removed: BTreeSet<String>,
    #[cfg(feature = "service-runtime")]
    duplicates: BTreeSet<String>,
    #[cfg(feature = "service-runtime")]
    hidden_direct: BTreeMap<String, HiddenDirect>,
    #[cfg(feature = "service-runtime")]
    identified_direct: BTreeSet<String>,
}

pub(super) type Rows = BTreeMap<String, Value>;

#[cfg(feature = "service-runtime")]
struct HiddenDirect {
    row: Value,
    unavailable: bool,
}

#[cfg(feature = "service-runtime")]
pub(super) enum DirectLookup<'a> {
    Existing(&'a Value),
    Missing,
    Unavailable,
    Ambiguous,
}

impl Directory {
    pub(super) fn decode(bytes: &[u8], now: DateTime<Utc>) -> Option<Self> {
        let typed = proto::fields(proto::decode("PaginatedWorldResponse", bytes).ok()?).ok()?;
        let fields = Fields::new(&typed);
        let user = fields.nested(3).and_then(|revision| revision.integer(1));
        let wire_items = proto::repeated_parts(bytes, 4).ok()?;
        let items = fields.repeated(4);
        if items.len() != wire_items.len()
            || user.is_some_and(|n| n < 0)
            || !provider_batch::accepts_ingress(
                0,
                items.len(),
                0,
                Checkpoints {
                    previous_bytes: 0,
                    next_bytes: 0,
                },
            )
        {
            return None;
        }
        let mut directory = Self {
            user: user.unwrap_or_default(),
            groups: BTreeMap::new(),
            skipped: 0,
            rows: Rows::new(),
            removed: BTreeSet::new(),
            #[cfg(feature = "service-runtime")]
            duplicates: BTreeSet::new(),
            #[cfg(feature = "service-runtime")]
            hidden_direct: BTreeMap::new(),
            #[cfg(feature = "service-runtime")]
            identified_direct: BTreeSet::new(),
        };
        for (item, wire) in items.iter().zip(wire_items) {
            let read = item.nested(4);
            let visible = visible(item, read.as_ref());
            let Some(id) = item.nested(1).and_then(|group| conversation_id(&group)) else {
                directory.skipped += usize::from(visible);
                continue;
            };
            let key = identity(&id);
            #[cfg(feature = "service-runtime")]
            if directory.removed.contains(&key) || directory.rows.contains_key(&key) {
                directory.duplicates.insert(key.clone());
            }
            #[cfg(feature = "service-runtime")]
            let has_direct_members = item
                .nested(6)
                .is_some_and(|members| !members.repeated(1).is_empty());
            if !visible {
                #[cfg(feature = "service-runtime")]
                if has_direct_members {
                    let candidate = row(id, item, read.as_ref(), wire, now);
                    if is_direct(&candidate) {
                        let unavailable = read.as_ref().is_some_and(|read| {
                            read.boolean(15) == Some(true) || read.integer(16) == Some(3)
                        });
                        directory.hidden_direct.insert(
                            key.clone(),
                            HiddenDirect {
                                row: candidate,
                                unavailable,
                            },
                        );
                    }
                }
                directory.removed.insert(key);
                continue;
            }
            if let Some(revision) = item
                .nested(2)
                .and_then(|revision| revision.integer(1))
                .filter(|&n| n > 0)
            {
                directory
                    .groups
                    .entry(key.clone())
                    .and_modify(|n| *n = (*n).max(revision))
                    .or_insert(revision);
            }
            let mapped = row(id, item, read.as_ref(), wire, now);
            #[cfg(feature = "service-runtime")]
            if has_direct_members && is_direct(&mapped) {
                directory.identified_direct.insert(key.clone());
            }
            directory.rows.insert(key, mapped);
        }
        directory
            .groups
            .retain(|id, _| !directory.removed.contains(id));
        if user.is_none()
            && directory.rows.is_empty()
            && directory.removed.is_empty()
            && fields.text(2).is_none_or(str::is_empty)
            && fields.repeated(1).is_empty()
        {
            return None;
        }
        Some(directory)
    }

    /// The world request proves explicit removals only. Edits made while
    /// the request was outstanding take precedence over its snapshot.
    pub(super) fn merge(
        self,
        storage: &Storage<'_>,
        current: &Rows,
        before: &Rows,
    ) -> Result<Option<Vec<Value>>, Error> {
        let mut merged = current.clone();
        for (id, mut row) in self.rows {
            if self.removed.contains(&id) {
                continue;
            }
            match (current.get(&id), before.get(&id)) {
                (Some(current), Some(before)) => merge_row(&mut row, current, before),
                (Some(_), None) | (None, Some(_)) => continue,
                (None, None) => {
                    let fields = super::super::fields::Fields::new(&row)?;
                    if !storage.may_restore_conversation(
                        fields.text("id")?.as_bytes(),
                        fields.time("latestMainMessageAt")?,
                    )? {
                        continue;
                    }
                }
            }
            merged.insert(id, row);
        }
        for id in self.removed {
            if current.get(&id) == before.get(&id) {
                merged.remove(&id);
            }
        }
        Ok((merged != *current).then(|| merged.into_values().collect()))
    }

    pub(super) fn direct_member(&self, conversation: &str, member: &str) -> bool {
        let key = identity(conversation);
        if self.removed.contains(&key) {
            return false;
        }
        let Some(row) = self
            .rows
            .get(&key)
            .filter(|row| row["kind"] == "directMessage")
        else {
            return false;
        };
        let Some(members) = row["members"].as_array() else {
            return false;
        };
        let members: BTreeSet<_> = members
            .iter()
            .filter_map(Value::as_str)
            .map(identity)
            .collect();
        members.len() == 2 && members.contains(&identity(member))
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn direct_target(&self, viewer: &str, peer: &str) -> DirectLookup<'_> {
        let matches = |row: &Value| {
            if !is_direct(row) {
                return false;
            }
            let Some(members) = row["members"].as_array() else {
                return false;
            };
            match members.as_slice() {
                [one] => one.as_str().is_some_and(|id| equivalent(id, peer)),
                [first, second] => first.as_str().zip(second.as_str()).is_some_and(|(a, b)| {
                    (equivalent(a, peer) && equivalent(b, viewer))
                        || (equivalent(a, viewer) && equivalent(b, peer))
                }),
                _ => false,
            }
        };
        let mut matches = self
            .rows
            .iter()
            .filter(|(id, _)| self.identified_direct.contains(*id))
            .map(|(id, row)| (id, row, false))
            .chain(
                self.hidden_direct
                    .iter()
                    .map(|(id, row)| (id, &row.row, row.unavailable)),
            )
            .filter(|(_, row, _)| matches(row));
        let Some((id, row, unavailable)) = matches.next() else {
            return DirectLookup::Missing;
        };
        if unavailable {
            return DirectLookup::Unavailable;
        }
        if self.duplicates.contains(id) || matches.next().is_some() {
            return DirectLookup::Ambiguous;
        }
        DirectLookup::Existing(row)
    }

    #[cfg(feature = "service-runtime")]
    pub(super) fn action_rows(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.rows
            .iter()
            .filter(|(id, _)| !self.removed.contains(*id) && !self.duplicates.contains(*id))
            .map(|(id, row)| (id.as_str(), row))
    }
}

#[cfg(feature = "service-runtime")]
fn is_direct(row: &Value) -> bool {
    matches!(
        row["kind"].as_str(),
        Some("directMessage" | "appDirectMessage")
    )
}

pub(super) fn table(rows: Vec<Value>) -> Result<Rows, Error> {
    rows.into_iter()
        .map(|row| {
            let key = identity(row["id"].as_str().ok_or(Error::Codec)?);
            Ok((key, row))
        })
        .collect()
}

fn merge_row(row: &mut Value, current: &Value, before: &Value) {
    let read_changed = ["readPosition", "markedUnreadAt"]
        .iter()
        .any(|&key| current[key] != before[key]);
    let mute_changed = ["isMuted", "notificationMuteUntil"]
        .iter()
        .any(|&key| current[key] != before[key]);
    for key in [
        "kind",
        "title",
        "avatarURL",
        "meeting",
        "lastActivity",
        "latestMainMessageAt",
        "unreadCount",
        "hasUnread",
        "readPosition",
        "notificationLevel",
        "markedUnreadAt",
        "isMuted",
        "notificationMuteUntil",
        "members",
        "memberCount",
        "isThreaded",
        "repliesEnabled",
        "hasUnreadThread",
        "historyClearedBefore",
    ] {
        if current[key] != before[key]
            || (read_changed && matches!(key, "unreadCount" | "hasUnread"))
            || (mute_changed && matches!(key, "isMuted" | "notificationMuteUntil"))
        {
            inherit(row, current, key);
        }
    }
    for key in ["title", "avatarURL", "meeting", "memberCount"] {
        if row[key].is_null() {
            inherit(row, current, key);
        }
    }
    if row["members"].as_array().is_some_and(Vec::is_empty) {
        inherit(row, current, "members");
    }
    if row["kind"] == "directMessage" && current["kind"] == "appDirectMessage" {
        inherit(row, current, "kind");
    }
    inherit(row, current, "id");
}

fn inherit(row: &mut Value, current: &Value, key: &str) {
    if let Some(value) = current.get(key) {
        row[key] = value.clone();
    } else if let Some(fields) = row.as_object_mut() {
        fields.remove(key);
    }
}

fn visible(item: &Fields<'_, '_>, read: Option<&Fields<'_, '_>>) -> bool {
    let Some(read) = read else {
        return true;
    };
    if read.boolean(15) == Some(true) || read.integer(16) == Some(3) {
        return false;
    }
    read.boolean(19).unwrap_or_else(|| {
        let hidden_at = read.integer(9).unwrap_or_default();
        hidden_at <= 0 || item.integer(3).is_some_and(|sort| sort > hidden_at)
    })
}

fn row(
    id: String,
    item: &Fields<'_, '_>,
    read: Option<&Fields<'_, '_>>,
    wire: &[u8],
    now: DateTime<Utc>,
) -> Value {
    let direct = item.nested(6).map(|dm| dm.repeated(1)).unwrap_or_default();
    let names = item.nested(20);
    let title = item
        .text(5)
        .or_else(|| names.as_ref().and_then(|names| names.text(3)));
    let group_type = item.integer(19);
    let kind = kind(
        &id,
        item.text(5).is_none() && names.is_some(),
        direct.len(),
        group_type,
        wire,
    );
    let mut members = direct;
    if members.is_empty() {
        members = names.map(|names| names.repeated(1)).unwrap_or_default();
    }
    let members: Vec<_> = members.iter().filter_map(|member| member.text(1)).collect();
    let integer = |field| read.and_then(|read| read.integer(field));
    let notification = read
        .and_then(|read| read.nested(12))
        .and_then(|settings| activity::notification_values(&settings, now));
    let activity::NotificationValues {
        level,
        muted,
        expiry,
    } = notification.unwrap_or_default();
    let level = unknown_notification(wire)
        .map(activity::notification_level)
        .or(level)
        .unwrap_or_else(|| "always".into());
    let head = integer(29);
    let position = integer(2);
    let marked = integer(18).filter(|&n| n > 0);
    let mut row = json!({
        "id":id, "kind":kind, "members":members,
        "isThreaded":threaded(item, group_type), "isMuted":muted.unwrap_or(false),
        "notificationLevel":level, "unreadCount":integer(4).unwrap_or_default(),
        "hasUnread":marked.is_some() || head.zip(position).is_some_and(|(head, read)| head > read)
    });
    if item.boolean(27) == Some(true) {
        row["repliesEnabled"] = json!(true);
    }
    if read.and_then(|read| read.boolean(25)) == Some(true) {
        row["hasUnreadThread"] = json!(true);
    }
    let total = item.nested(30).map_or(0, |counts| {
        counts
            .repeated(1)
            .iter()
            .filter(|count| count.integer(3) == Some(2))
            .filter_map(|count| count.integer(1))
            .sum::<i64>()
    });
    if total > 0 {
        row["memberCount"] = json!(total);
    }
    for (key, value) in [
        ("title", title.map(String::from)),
        ("avatarURL", item.text(16).and_then(https_avatar)),
        ("lastActivity", item.integer(3).and_then(micros)),
        ("readPosition", position.and_then(micros)),
        ("markedUnreadAt", marked.and_then(micros)),
        ("notificationMuteUntil", expiry),
        (
            "historyClearedBefore",
            integer(14).filter(|&n| n > 0).and_then(micros),
        ),
        (
            "latestMainMessageAt",
            head.filter(|&n| n > 0).and_then(micros),
        ),
    ] {
        if let Some(value) = value {
            row[key] = json!(value);
        }
    }
    row
}

fn kind(
    id: &str,
    named_for_members: bool,
    dm_count: usize,
    group_type: Option<i64>,
    wire: &[u8],
) -> String {
    let space = id.starts_with("space/");
    let known = match group_type {
        _ if space && named_for_members => "groupDirectMessage",
        Some(1 | 6) => "directMessage",
        Some(2) => "appDirectMessage",
        Some(3) => "groupDirectMessage",
        Some(4 | 5 | 7) => "space",
        Some(10) => "meetChat",
        _ if !space && dm_count <= 2 => "directMessage",
        _ if !space => "groupDirectMessage",
        _ => {
            if let Some(value) = varints(wire, 19).find(|raw| !matches!(raw, 0..=7 | 10)) {
                return format!("attributeCheckerGroupType{value}");
            }
            "space"
        }
    };
    known.into()
}

fn unknown_notification(wire: &[u8]) -> Option<u64> {
    proto::repeated_parts(wire, 4)
        .ok()?
        .into_iter()
        .filter_map(|state| proto::repeated_parts(state, 12).ok())
        .flatten()
        .flat_map(|settings| varints(settings, 2))
        .filter(|level| *level > 5)
        .last()
}

pub(super) fn varints(mut wire: &[u8], number: u64) -> impl Iterator<Item = u64> + '_ {
    std::iter::from_fn(move || {
        while let Some(field) = read_field(wire) {
            wire = &wire[field.end..];
            if field.number == number && field.wire_type == 0 {
                return Some(field.varint);
            }
        }
        None
    })
}

fn threaded(item: &Fields<'_, '_>, group_type: Option<i64>) -> bool {
    match group_type {
        Some(5) => true,
        Some(4 | 10) => false,
        _ if item.nested(15).is_some() => true,
        _ if item.nested(14).is_some() => false,
        _ => item
            .nested(7)
            .is_some_and(|group| group.boolean(3) != Some(true)),
    }
}
