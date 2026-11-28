use super::super::{OperationFailure, WireError, encode, encode_deadline, value};
use super::records::Record;
use super::{projection::conversation_kind, provider_failure, records::identity, settings};
use crate::storage::{Database, Error, RegistryPolicy, Storage};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    format,
    string::{String, ToString},
    vec::Vec,
};

struct Policy {
    revision: i64,
    settings: Value,
}

pub(super) struct Change<'a> {
    expected: &'a str,
    bytes: Vec<u8>,
}

impl<'a> Change<'a> {
    pub fn personal(input: &'a Value) -> Result<Self, OperationFailure> {
        let (expected, fields) = Self::fields(input).map_err(bad_payload)?;
        let mut value =
            settings::settings(settings::required(fields, "settings").map_err(bad_payload)?)
                .map_err(bad_payload)?;
        if value["schemaVersion"] != settings::SCHEMA_VERSION {
            return Err(failure("unsupportedOperation"));
        }
        value
            .as_object_mut()
            .ok_or_else(provider_failure)?
            .remove("sharedDefaults");
        let change = Self::encode(expected, &value)?;
        if !settings::has_unique_scopes(&value).map_err(bad_payload)? {
            return Err(failure("invalidRequest"));
        }
        Ok(change)
    }

    pub fn defaults(input: &'a Value, now: DateTime<Utc>) -> Result<Self, OperationFailure> {
        let (expected, fields) = Self::fields(input).map_err(bad_payload)?;
        let rule = settings::rule(settings::required(fields, "rule").map_err(bad_payload)?)
            .map_err(bad_payload)?;
        let value = json!({
            "schemaVersion": settings::SCHEMA_VERSION,
            "records": [{
                "scope": {"type": "global"},
                "value": {"type": "rule", "rule": rule},
                "modifiedAt": encode_deadline(now).map_err(bad_payload)?,
                "modifiedBy": "shared-defaults"
            }]
        });
        Self::encode(expected, &value)
    }

    fn fields(
        input: &'a Value,
    ) -> Result<(&'a str, &'a serde_json::Map<String, Value>), WireError> {
        let fields = settings::object(input)?;
        let expected = settings::text(settings::required(fields, "expectedRevision")?)?;
        Ok((expected, fields))
    }

    fn encode(expected: &'a str, value: &Value) -> Result<Self, OperationFailure> {
        let bytes = encode(value).map_err(bad_payload)?;
        if bytes.len() > 1024 * 1024 {
            return Err(failure("frameTooLarge"));
        }
        Ok(Self { expected, bytes })
    }

    pub fn write(self, storage: &mut Storage<'_>, target: RegistryPolicy<'_>) -> Result<(), Error> {
        storage.write_registry_policy(&target, self.expected.as_bytes(), &self.bytes, |bytes| {
            decode_settings(bytes).map(|_| ())
        })?;
        Ok(())
    }
}

pub(super) fn defaults(principal: &str) -> RegistryPolicy<'_> {
    RegistryPolicy::Default {
        principal: principal.as_bytes(),
    }
}

pub(super) fn personal(record: &Record) -> RegistryPolicy<'_> {
    RegistryPolicy::Personal {
        principal: record.principal.as_bytes(),
        identity: record.self_id.as_bytes(),
    }
}

pub(super) fn read_default(storage: &Storage<'_>, principal: &str) -> Result<Value, Error> {
    let stored = read(storage, defaults(principal))?;
    Ok(json!({"revision": stored.revision.to_string(), "settings": stored.settings}))
}

pub(super) fn read_personal(storage: &Storage<'_>, record: &Record) -> Result<Value, Error> {
    let own = read(storage, personal(record))?;
    let shared = read(storage, defaults(&record.principal))?;
    let revision = revision(own.revision, shared.revision);
    let mut settings = own.settings;
    // Personal settings cannot persist an inherited value from the client.
    let fields = settings.as_object_mut().ok_or(Error::Codec)?;
    fields.remove("sharedDefaults");
    if let Some(rule) = global_rule(&shared.settings) {
        fields.insert("sharedDefaults".into(), rule.clone());
    }
    Ok(json!({"revision": revision, "settings": settings}))
}

pub(super) fn notification_settings(
    storage: &Storage<'_>,
    record: &Record,
) -> Result<Value, Error> {
    Ok(read_personal(storage, record)?["settings"].take())
}

#[derive(Clone, Copy)]
pub(super) enum Privacy {
    Typing,
    #[cfg(feature = "service-runtime")]
    ReadReceipts,
}

impl Privacy {
    fn field(self) -> &'static str {
        match self {
            Self::Typing => "sharesTyping",
            #[cfg(feature = "service-runtime")]
            Self::ReadReceipts => "readReceipts",
        }
    }

    fn default_enabled(self) -> bool {
        match self {
            Self::Typing => false,
            #[cfg(feature = "service-runtime")]
            Self::ReadReceipts => true,
        }
    }
}

pub(super) struct PrivacyRules {
    inherited: bool,
    conversations: std::collections::BTreeMap<String, bool>,
    sections: std::collections::BTreeMap<String, bool>,
}

impl PrivacyRules {
    pub(super) fn read(
        registry: &mut Database,
        record: &Record,
        permission: Privacy,
    ) -> Result<Self, OperationFailure> {
        registry
            .read(|storage| {
                let own = read(storage, personal(record))?;
                let shared = read(storage, defaults(&record.principal))?;
                for policy in [&own, &shared] {
                    if policy.settings["schemaVersion"] != settings::SCHEMA_VERSION
                        || !settings::has_unique_scopes(&policy.settings)
                            .map_err(|_| Error::Codec)?
                    {
                        return Err(Error::Codec);
                    }
                }
                let mut inherited = global_rule(&shared.settings)
                    .and_then(|rule| rule[permission.field()].as_bool())
                    .unwrap_or_else(|| permission.default_enabled());
                let mut conversations = std::collections::BTreeMap::new();
                let mut sections = std::collections::BTreeMap::new();
                for item in own.settings["records"].as_array().ok_or(Error::Codec)? {
                    let value = &item["value"];
                    let scope = &item["scope"];
                    let Some(enabled) = value["rule"][permission.field()]
                        .as_bool()
                        .filter(|_| value["type"] == "rule")
                    else {
                        continue;
                    };
                    match scope["type"].as_str() {
                        Some("global") => inherited = enabled,
                        Some("section") => {
                            let section = scope["section"].as_str().ok_or(Error::Codec)?;
                            sections.insert(identity(section), enabled);
                        }
                        Some("conversation") => {
                            let conversation =
                                scope["conversationID"].as_str().ok_or(Error::Codec)?;
                            conversations.insert(identity(conversation), enabled);
                        }
                        _ => {}
                    }
                }
                Ok(Self {
                    inherited,
                    conversations,
                    sections,
                })
            })
            .map_err(|_| failure("policyUnavailable"))
    }

    pub(super) fn permits(&self, storage: &Storage<'_>, id: &str) -> Result<bool, Error> {
        let Some(kind) = conversation_kind(storage, id)? else {
            return Ok(false);
        };
        let section = match kind.as_str() {
            "directMessage" => "directMessages",
            "groupDirectMessage" => "groupChats",
            "space" => "spaces",
            "appDirectMessage" => "apps",
            "meetChat" => "meetChats",
            _ => "other",
        };
        Ok(self
            .conversations
            .get(&identity(id))
            .or_else(|| self.sections.get(section))
            .copied()
            .unwrap_or(self.inherited))
    }
}

pub(super) fn published_revision(
    storage: &Storage<'_>,
    record: &Record,
) -> Result<Option<String>, Error> {
    let personal = storage.registry_policy(&personal(record), |_| Ok(()))?;
    let defaults = storage.registry_policy(&defaults(&record.principal), |_| Ok(()))?;
    Ok((personal != 0 || defaults != 0).then(|| revision(personal, defaults)))
}

fn read(storage: &Storage<'_>, target: RegistryPolicy<'_>) -> Result<Policy, Error> {
    let mut settings = json!({"schemaVersion": settings::SCHEMA_VERSION, "records": []});
    let revision = storage.registry_policy(&target, |bytes| {
        settings = decode_settings(bytes)?;
        Ok(())
    })?;
    Ok(Policy { revision, settings })
}

fn decode_settings(bytes: &[u8]) -> Result<Value, Error> {
    let value = value::parse(bytes)
        .and_then(value::payload)
        .map_err(|_| Error::Codec)?;
    settings::settings(&value).map_err(|_| Error::Codec)
}

fn global_rule(settings: &Value) -> Option<&Value> {
    let records = settings["records"].as_array()?;
    let record = records
        .iter()
        .find(|record| record["scope"]["type"] == "global")?;
    (record["value"]["type"] == "rule").then(|| &record["value"]["rule"])
}

fn revision(personal: i64, defaults: i64) -> String {
    if defaults == 0 {
        personal.to_string()
    } else {
        format!("{personal}:{defaults}")
    }
}

pub(super) fn storage_failure(error: Error) -> OperationFailure {
    match error {
        Error::RevisionConflict => failure("revisionConflict"),
        Error::FrameTooLarge => failure("frameTooLarge"),
        Error::Overloaded => failure("overloaded"),
        Error::Invalid => failure("invalidRequest"),
        _ => provider_failure(),
    }
}

fn bad_payload(_: WireError) -> OperationFailure {
    provider_failure()
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}
