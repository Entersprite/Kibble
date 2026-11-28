use super::{Binding, Session};
use crate::account_watch;
use crate::service::Authentication;
use crate::service_wire::{
    WireError,
    value::{object, parse, payload, string},
};
use crate::storage::{Error, RegistryAccount, Storage};
use serde_json::{Map, Value, json, value::RawValue};
use std::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};
use unicode_normalization::UnicodeNormalization;

pub(super) fn equivalent(a: &str, b: &str) -> bool {
    a == b || a.nfc().eq(b.nfc())
}

pub(super) fn identity(text: &str) -> String {
    text.nfc().collect()
}

pub(super) struct Record {
    pub id: String,
    pub principal: String,
    pub revision: String,
    pub credential_generation: String,
    pub removing: bool,
    #[cfg(feature = "service-runtime")]
    pub forgets_settings: bool,
    pub enabled: bool,
    authentication: Option<String>,
    pub self_id: String,
    pub(super) label: String,
    pub(super) position: Option<i64>,
    profile: Option<Value>,
}

impl Record {
    pub(super) fn edit(
        &self,
        storage: &mut Storage<'_>,
        fields: &[(&str, Value)],
    ) -> Result<(), Error> {
        let mut record = None;
        storage.registry_account(self.id.as_bytes(), |bytes| {
            record = Some(
                serde_json::from_slice::<BTreeMap<String, Box<RawValue>>>(bytes)
                    .map_err(|_| Error::Codec)?,
            );
            Ok(())
        })?;
        let mut record = record.ok_or(Error::Conflict)?;
        for (key, value) in fields {
            if value.is_null() {
                record.remove(*key);
            } else {
                record.insert(
                    (*key).into(),
                    serde_json::value::to_raw_value(value).map_err(|_| Error::Codec)?,
                );
            }
        }
        save_account(
            storage,
            &self.id,
            &self.principal,
            &self.self_id,
            &record,
            self.removing,
        )
    }

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut fields = object(parse(bytes)?)?;
        let id = string(fields.required("id")?)?;
        let revision = fields.optional("revision").map(string).transpose()?;
        let credential_generation = string(fields.required("credentialGeneration")?)?;
        Ok(Self {
            revision: revision.unwrap_or_else(|| std::format!("initial:{id}")),
            credential_generation,
            id,
            principal: string(fields.required("principalID")?)?,
            self_id: string(fields.required("selfID")?)?,
            label: string(fields.required("label")?)?,
            removing: boolean(fields.required("isRemoving")?)?,
            #[cfg(feature = "service-runtime")]
            forgets_settings: fields
                .optional("forgetsSettings")
                .map(boolean)
                .transpose()?
                .unwrap_or(false),
            enabled: boolean(fields.required("isEnabled")?)?,
            authentication: fields
                .optional("authenticationState")
                .map(string)
                .transpose()?,
            position: fields
                .optional("position")
                .map(|value| serde_json::from_str(value.get()).map_err(|_| WireError::InvalidValue))
                .transpose()?,
            profile: fields.optional("profile").map(profile).transpose()?,
        })
    }

    pub fn visible(&self, context: Session<'_>) -> bool {
        account_watch::account_visible(
            equivalent(&self.principal, context.principal),
            context.allows_account(&self.id),
        )
    }

    pub fn authentication(&self) -> Authentication {
        match self.authentication.as_deref() {
            None => Authentication::Available,
            Some("erasing") => Authentication::Erasing,
            Some("required") => Authentication::Required,
            Some(_) => Authentication::Unknown,
        }
    }

    fn summary(&self, policy_revision: Option<String>) -> Value {
        let mut summary = Map::new();
        summary.insert("id".into(), json!(self.id));
        summary.insert("selfID".into(), json!(self.self_id));
        summary.insert("label".into(), json!(self.label));
        summary.insert("revision".into(), json!(self.revision));
        summary.insert("isEnabled".into(), json!(self.enabled));
        summary.insert("isRemoving".into(), json!(self.removing));
        summary.insert("isReady".into(), json!(false));
        summary.insert("connection".into(), json!({"type": "disconnected"}));
        summary.insert("capabilities".into(), disconnected_capabilities());
        if let Some(revision) = policy_revision {
            summary.insert("policyRevision".into(), json!(revision));
        }
        if let Some(state) = &self.authentication {
            summary.insert("authenticationState".into(), json!(state));
        }
        if let Some(profile) = &self.profile {
            summary.insert("profile".into(), profile.clone());
        }
        Value::Object(summary)
    }
}

pub(super) fn save_account(
    storage: &mut Storage<'_>,
    id: &str,
    principal: &str,
    self_id: &str,
    record: &impl serde::Serialize,
    removing: bool,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec(record).map_err(|_| Error::Codec)?;
    storage.save_registry_account(
        &RegistryAccount {
            id: id.as_bytes(),
            principal: principal.as_bytes(),
            identity: self_id.as_bytes(),
        },
        &bytes,
        removing,
        equivalent_bytes,
    )
}

pub(super) fn equivalent_bytes(left: &[u8], right: &[u8]) -> bool {
    core::str::from_utf8(left)
        .ok()
        .zip(core::str::from_utf8(right).ok())
        .is_some_and(|(left, right)| equivalent(left, right))
}

pub(super) fn accounts(storage: &Storage<'_>) -> Result<BTreeMap<String, Record>, Error> {
    let mut records = BTreeMap::new();
    storage.registry_accounts(|bytes| {
        let record = Record::decode(bytes).map_err(|_| Error::Codec)?;
        if records.insert(identity(&record.id), record).is_some() {
            return Err(Error::Codec);
        }
        Ok(())
    })?;
    Ok(records)
}

pub(super) fn account_summaries(
    storage: &Storage<'_>,
    context: Session<'_>,
    bindings: &BTreeMap<String, Binding>,
) -> Result<Vec<Value>, Error> {
    let records = accounts(storage)?;
    Ok(visible_accounts(&records, context)
        .into_iter()
        .map(|(key, record)| account_summary(storage, record, bindings.get(key)))
        .collect())
}

pub(super) fn visible_accounts<'a>(
    records: &'a BTreeMap<String, Record>,
    context: Session<'_>,
) -> Vec<(&'a String, &'a Record)> {
    let mut visible: Vec<_> = records
        .iter()
        .filter(|(_, record)| record.visible(context))
        .collect();
    visible.sort_unstable_by_key(|(id, record)| (record.position.unwrap_or(i64::MAX), *id));
    visible
}

pub(super) fn account_summary(
    storage: &Storage<'_>,
    record: &Record,
    _binding: Option<&Binding>,
) -> Value {
    let revision = super::policy::published_revision(storage, record)
        .ok()
        .flatten();
    let summary = record.summary(revision);
    #[cfg(feature = "service-runtime")]
    if let Some(status) = _binding.and_then(|binding| {
        (record.enabled
            && !record.removing
            && record.authentication() == Authentication::Available
            && equivalent(&binding.revision, &record.revision))
        .then_some(binding.runtime.as_ref())
        .flatten()
    }) {
        return status.summary(summary);
    }
    summary
}

fn boolean(raw: &RawValue) -> Result<bool, WireError> {
    match raw.get() {
        "true" => Ok(true),
        "false" => Ok(false),
        "null" => Err(WireError::NullField),
        _ => Err(WireError::WrongType),
    }
}

fn profile(raw: &RawValue) -> Result<Value, WireError> {
    let mut fields = object(raw)?;
    let mut profile = Map::new();
    for key in ["displayName", "email"] {
        if let Some(text) = fields
            .optional(key)
            .map(string)
            .transpose()?
            .as_deref()
            .and_then(bounded_profile)
        {
            profile.insert(key.into(), json!(text));
        }
    }
    let organization = fields
        .optional("organization")
        .map(organization)
        .transpose()?;
    profile.insert(
        "organization".into(),
        organization.unwrap_or_else(|| json!({"type": "unstated"})),
    );
    Ok(Value::Object(profile))
}

fn organization(raw: &RawValue) -> Result<Value, WireError> {
    let mut fields = object(raw)?;
    match string(fields.required("type")?)?.as_str() {
        "unstated" => Ok(json!({"type": "unstated"})),
        "personal" => Ok(json!({"type": "personal"})),
        "managed" => {
            let domain = string(fields.required("domain")?)?;
            Ok(bounded_profile(&domain).map_or_else(
                || json!({"type": "unstated"}),
                |domain| json!({"type": "managed", "domain": domain}),
            ))
        }
        _ => payload(raw),
    }
}

fn bounded_profile(text: &str) -> Option<&str> {
    let text = text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{200b}');
    (!text.is_empty() && text.len() <= 512).then_some(text)
}

pub(super) fn disconnected_capabilities() -> Value {
    let mut flags = Map::new();
    for name in [
        "canDeleteMessages",
        "canDownloadFiles",
        "canEditMessages",
        "canFetchAttachments",
        "canFetchCustomEmoji",
        "canFetchRemoteImages",
        "canMarkRead",
        "canMention",
        "canMentionNonMembers",
        "canReact",
        "canSearchMessages",
        "canSendAttachments",
        "canSendMessages",
        "canSendTypingState",
        "canSetNotificationLevel",
        "canSetStatus",
        "receivesReadReceipts",
        "receivesTypingState",
        "supportsHistoryCatchUp",
        "supportsThreads",
    ] {
        flags.insert(name.into(), Value::Bool(false));
    }
    flags.insert("extendedFlags".into(), json!([]));
    flags.insert("messageSearchFilters".into(), json!([]));
    Value::Object(flags)
}
