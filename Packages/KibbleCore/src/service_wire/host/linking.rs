use super::{
    ControlHost, OperationFailure, Request, Session, accountless,
    provider::{LIMITS, commands::storage_failure, seconds},
    records::{Record, accounts, equivalent, identity},
    refusal,
};
use crate::{
    link::Phase,
    service::{Authentication, Failure},
    service_wire::{encode_deadline, registry::client_operation_birth},
    storage::{Error, OperationBirth, RegistryLink, Storage},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, string::String, vec::Vec};

#[cfg(feature = "service-runtime")]
pub(super) mod execution;

const MAXIMUM_PENDING_LINKS: usize = 8;
const CAPTURE_LIFETIME: TimeDelta = TimeDelta::minutes(20);

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Intent {
    id: String,
    #[serde(rename = "operationID")]
    operation: String,
    #[serde(rename = "principalID")]
    principal: String,
    #[serde(rename = "deviceID")]
    device: String,
    #[serde(rename = "targetAccountID", skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(rename = "accountID")]
    account: String,
    generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removal_revision: Option<String>,
    expires_at: String,
    #[serde(rename = "resolvedAccountID", skip_serializing_if = "Option::is_none")]
    resolved: Option<String>,
    phase: String,
    #[serde(rename = "selfID", skip_serializing_if = "Option::is_none")]
    self_id: Option<String>,
    label: String,
}

impl Intent {
    #[cfg(feature = "service-runtime")]
    fn expiry(&self) -> Result<DateTime<Utc>, Error> {
        crate::service_wire::parse_deadline(&self.expires_at).map_err(|_| Error::Codec)
    }

    fn phase(&self) -> Phase {
        Phase::from_wire(self.phase.as_bytes())
    }

    fn owned_by(&self, context: Session<'_>) -> bool {
        crate::account_watch::link_visible(
            context.can_link,
            equivalent(&self.principal, context.principal),
            equivalent(&self.device, context.device),
            self.target
                .as_deref()
                .is_none_or(|target| context.allows_account(target)),
            false,
        )
    }

    fn summary(&self) -> Value {
        json!({"id":self.id,"accountID":self.resolved.as_ref().unwrap_or(&self.account),"phase":self.phase})
    }

    fn insert(&self, storage: &mut Storage<'_>) -> Result<(), Error> {
        self.save(storage, |_| Err(Error::Conflict))
    }

    fn save(
        &self,
        storage: &mut Storage<'_>,
        validate: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let record = serde_json::to_vec(self).map_err(|_| Error::Codec)?;
        storage.save_registry_link(
            &RegistryLink {
                id: self.id.as_bytes(),
                principal: self.principal.as_bytes(),
                device: self.device.as_bytes(),
                operation: self.operation.as_bytes(),
                record: &record,
                phase: self.phase.as_bytes(),
                born_at: client_operation_birth(&self.operation),
            },
            validate,
        )
    }
}

pub(super) fn pending_links(
    storage: &Storage<'_>,
    context: Session<'_>,
) -> Result<Vec<Value>, Error> {
    if !context.can_link {
        return Ok(Vec::new());
    }
    Ok(intents(storage)?
        .into_values()
        .filter(|intent| intent.owned_by(context) && !intent.phase().is_terminal())
        .map(|intent| intent.summary())
        .collect())
}

fn intents(storage: &Storage<'_>) -> Result<BTreeMap<String, Intent>, Error> {
    let mut intents = BTreeMap::new();
    storage.registry_links(|bytes| {
        let intent: Intent = serde_json::from_slice(bytes).map_err(|_| Error::Codec)?;
        if intents.insert(identity(&intent.id), intent).is_some() {
            return Err(Error::Codec);
        }
        Ok(())
    })?;
    Ok(intents)
}

impl ControlHost {
    pub(super) fn account_link(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        accountless(request).map_err(refusal)?;
        if !context.can_link {
            return Err(refusal(Failure::NotAuthorized));
        }
        if request.operation == "beginAccountLink" {
            return self.begin_link(request, context, now);
        }
        let id = link_id(request)?;
        let intent = self
            .registry
            .read(|store| owned_intent(store, id, context))
            .map_err(storage_failure)?
            .ok_or_else(|| refusal(Failure::NotAuthorized))?;
        if request.operation == "getAccountLink" || intent.phase().is_terminal() {
            return Ok(intent.summary());
        }
        Err(refusal(Failure::UnsupportedOperation))
    }

    fn begin_link(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Value, OperationFailure> {
        if self.ownership.is_none() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let payload = &request.payload;
        let operation = payload["operationID"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or_else(invalid_request)?;
        let target = match &payload["targetAccountID"] {
            Value::Null => None,
            Value::String(id) if !id.is_empty() => Some(id.as_str()),
            _ => return Err(invalid_request()),
        };
        let expiry = now
            .checked_add_signed(CAPTURE_LIFETIME)
            .ok_or_else(invalid_request)?;
        let result = self
            .registry
            .write(|store| {
                store.prune_registry_links(LIMITS, seconds(now), |_| Ok(()))?;
                let pending = intents(store)?;
                let same_principal = pending
                    .values()
                    .filter(|link| equivalent(context.principal, &link.principal));
                if let Some(saved) = same_principal.clone().find(|link| {
                    equivalent(context.device, &link.device)
                        && equivalent(operation, &link.operation)
                }) {
                    if !saved.owned_by(context) {
                        return Ok(Err(refusal(Failure::NotAuthorized)));
                    }
                    let matches = match (target, saved.target.as_deref()) {
                        (Some(requested), Some(saved)) => equivalent(requested, saved),
                        (None, None) => true,
                        _ => false,
                    };
                    return Ok(if matches {
                        Ok(saved.summary())
                    } else {
                        Err(failure("operationConflict"))
                    });
                }
                let birth = operation_birth(operation);
                match store.admit_registry_link(
                    operation.as_bytes(),
                    context.principal.as_bytes(),
                    birth,
                    LIMITS,
                    seconds(now),
                ) {
                    Err(error @ (Error::Invalid | Error::Expired | Error::Overloaded)) => {
                        return Ok(Err(storage_failure(error)));
                    }
                    result => result?,
                }
                if same_principal
                    .filter(|link| !link.phase().is_terminal())
                    .count()
                    >= MAXIMUM_PENDING_LINKS
                {
                    return Ok(Err(refusal(Failure::Overloaded)));
                }
                let records = accounts(store)?;
                let target = match target
                    .map(|id| reconnect_target(&records, id, context))
                    .transpose()
                {
                    Ok(target) => target,
                    Err(error) => return Ok(Err(refusal(error))),
                };
                let intent = Intent {
                    id: fresh_id(),
                    operation: operation.into(),
                    principal: context.principal.into(),
                    device: context.device.into(),
                    target: target.map(|record| record.id.clone()),
                    account: target.map_or_else(fresh_id, |record| record.id.clone()),
                    generation: fresh_id(),
                    previous_generation: target.map(|record| record.credential_generation.clone()),
                    removal_revision: Some(std::format!("{}", store.registry_removal_revision()?)),
                    expires_at: encode_deadline(expiry).map_err(|_| Error::Invalid)?,
                    resolved: None,
                    phase: "pendingCapture".into(),
                    self_id: None,
                    label: target.map_or_else(|| "Account".into(), |record| record.label.clone()),
                };
                intent.insert(store)?;
                Ok(Ok(intent.summary()))
            })
            .map_err(storage_failure)?;
        #[cfg(feature = "service-runtime")]
        if result.is_ok() {
            self.link_work.note_capture_expiry(expiry);
        }
        result
    }

    #[cfg(feature = "service-host-ffi")]
    pub(crate) fn link_capture_intent(
        &mut self,
        bytes: &[u8],
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>, super::EndpointError> {
        use super::EndpointError;
        let request = super::decode(bytes)?;
        super::Version::CURRENT
            .negotiate(request.header.version)
            .map_err(EndpointError::Refused)?;
        crate::service::check_availability(
            self.ready,
            request.deadline.is_some_and(|deadline| deadline <= now),
        )
        .map_err(EndpointError::Refused)?;
        accountless(&request).map_err(EndpointError::Refused)?;
        if request.operation != "getAccountLink" || self.ownership.is_none() {
            return Err(EndpointError::Refused(Failure::UnsupportedOperation));
        }
        let invalid = EndpointError::Decode(crate::service_wire::WireError::InvalidValue);
        let id = link_id(&request).map_err(|_| invalid)?;
        self.registry
            .read(|store| {
                let Some(intent) = owned_intent(store, id, context)? else {
                    return Ok(Err(EndpointError::Refused(Failure::NotAuthorized)));
                };
                if !intent.phase().permits_capture(intent.expiry()? <= now) {
                    return Ok(Err(invalid));
                }
                if let Some(target) = &intent.target {
                    let records = accounts(store)?;
                    let target = match reconnect_target(&records, target, context) {
                        Ok(record) => record,
                        Err(error) => return Ok(Err(EndpointError::Refused(error))),
                    };
                    if !intent
                        .previous_generation
                        .as_ref()
                        .is_some_and(|generation| {
                            equivalent(generation, &target.credential_generation)
                        })
                    {
                        return Ok(Err(EndpointError::Refused(Failure::StaleAccount)));
                    }
                }
                serde_json::to_vec(&intent)
                    .map(Ok)
                    .map_err(|_| Error::Codec)
            })
            .map_err(|_| EndpointError::Storage)?
    }
}

fn reconnect_target<'a>(
    records: &'a BTreeMap<String, Record>,
    id: &str,
    context: Session<'_>,
) -> Result<&'a Record, Failure> {
    let record = records
        .get(&identity(id))
        .filter(|record| record.visible(context) && !record.removing)
        .ok_or(Failure::NotAuthorized)?;
    match record.authentication() {
        Authentication::Available | Authentication::Required => Ok(record),
        Authentication::Erasing => Err(Failure::AccountCleanupPending),
        Authentication::Unknown => Err(Failure::UnsupportedOperation),
    }
}

fn owned_intent(
    storage: &Storage<'_>,
    id: &str,
    context: Session<'_>,
) -> Result<Option<Intent>, Error> {
    if !context.can_link {
        return Ok(None);
    }
    Ok(intents(storage)?
        .remove(&identity(id))
        .filter(|intent| intent.owned_by(context)))
}

fn operation_birth(operation: &str) -> OperationBirth {
    let operation = operation.strip_prefix("send:").unwrap_or(operation);
    match client_operation_birth(operation) {
        Some(birth) => OperationBirth::Timed(birth),
        None if operation.starts_with("op1:") => OperationBirth::Invalid,
        None => OperationBirth::Legacy,
    }
}

fn link_id(request: &Request) -> Result<&str, OperationFailure> {
    request.payload["linkID"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid_request)
}

fn fresh_id() -> String {
    std::format!("{}", uuid::Uuid::new_v4()).to_ascii_uppercase()
}

fn invalid_request() -> OperationFailure {
    failure("invalidRequest")
}

fn failure(code: &str) -> OperationFailure {
    OperationFailure {
        code: code.into(),
        details: None,
    }
}
