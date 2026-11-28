use crate::service_wire::host::records::{equivalent, identity};
use core::ops::Range;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, string::String, vec::Vec};

const MAX_BYTES: usize = 512 * 1024;
const MAX_GROUPS: usize = 4_096;

#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    User,
    Group(&'a str),
}

#[derive(Default)]
pub(super) struct RecoveredRevisions {
    user: Option<Range<i64>>,
    groups: BTreeMap<String, Range<i64>>,
}

impl RecoveredRevisions {
    pub(super) fn is_empty(&self) -> bool {
        self.user.is_none() && self.groups.is_empty()
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn remember(&mut self, scope: Scope<'_>, range: Range<i64>) {
        match scope {
            Scope::User => self.user = Some(range),
            Scope::Group(id) => {
                self.groups.insert(identity(id), range);
            }
        }
    }

    pub(super) fn includes(&self, scope: Scope<'_>, revision: i64) -> bool {
        let range = match scope {
            Scope::User => self.user.as_ref(),
            Scope::Group(id) => self
                .groups
                .get(id)
                .or_else(|| self.groups.get(&identity(id))),
        };
        range.is_some_and(|range| range.contains(&revision))
    }
}

pub(super) enum CursorError {
    MissingBaseline,
    Invalid,
    AccountMismatch,
}

/// Stored in the same format as the embedded Google provider's checkpoint.
#[derive(Deserialize, Serialize)]
pub(super) struct Cursor {
    baseline: bool,
    groups: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    user: i64,
    version: i64,
}

impl Cursor {
    #[cfg(feature = "provider-http")]
    pub(super) fn baseline(member: &str, user: i64, groups: BTreeMap<String, i64>) -> Self {
        Self {
            baseline: true,
            groups,
            identity: Some(member.into()),
            user,
            version: 1,
        }
    }

    pub(super) fn read(bytes: Option<&[u8]>, member: &str) -> Result<Self, CursorError> {
        let bytes = bytes.ok_or(CursorError::MissingBaseline)?;
        if bytes.len() > MAX_BYTES {
            return Err(CursorError::Invalid);
        }
        let mut cursor: Self = serde_json::from_slice(bytes).map_err(|_| CursorError::Invalid)?;
        if cursor.version != 1
            || cursor.user < 0
            || cursor.groups.len() > MAX_GROUPS
            || cursor.groups.values().any(|&revision| revision < 0)
        {
            return Err(CursorError::Invalid);
        }
        if member.is_empty()
            || cursor
                .identity
                .as_ref()
                .is_some_and(|saved| !equivalent(saved, member))
        {
            return Err(CursorError::AccountMismatch);
        }
        if !cursor.baseline {
            return Err(CursorError::MissingBaseline);
        }
        cursor.identity.get_or_insert_with(|| member.into());
        Ok(cursor)
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, CursorError> {
        if self.groups.len() > MAX_GROUPS {
            return Err(CursorError::Invalid);
        }
        let bytes = serde_json::to_vec(self).map_err(|_| CursorError::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(CursorError::Invalid);
        }
        Ok(bytes)
    }

    #[cfg(feature = "provider-http")]
    pub(super) fn position(&self, scope: Scope<'_>) -> i64 {
        match scope {
            Scope::User => self.user,
            Scope::Group(id) => self
                .groups
                .iter()
                .find(|(key, _)| equivalent(key, id))
                .map_or(0, |(_, &revision)| revision),
        }
    }

    pub(super) fn advance(&mut self, scope: Scope<'_>, next: i64) -> bool {
        let current = match scope {
            Scope::User => &mut self.user,
            Scope::Group(id) => {
                let key = self
                    .groups
                    .keys()
                    .find(|key| equivalent(key, id))
                    .cloned()
                    .unwrap_or_else(|| identity(id));
                self.groups.entry(key).or_default()
            }
        };
        if next <= *current {
            return false;
        }
        *current = next;
        true
    }
}
