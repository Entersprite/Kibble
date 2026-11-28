use super::{
    ControlHost, OperationFailure, Request, Session, accountless, provider_failure,
    records::{account_summaries, accounts, identity, visible_accounts},
    refusal,
};
use crate::{service::Failure, storage::Error};
use serde_json::Value;
#[cfg(feature = "service-runtime")]
use std::string::String;
use std::{collections::BTreeSet, vec::Vec};

const MAXIMUM_ORDER: usize = 256;

impl ControlHost {
    pub(super) fn reorder_accounts(
        &mut self,
        request: &Request,
        context: Session<'_>,
    ) -> Result<Value, OperationFailure> {
        accountless(request).map_err(refusal)?;
        if !context.can_link {
            return Err(refusal(Failure::NotAuthorized));
        }
        if self.ownership.is_none() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let requested = request.payload["accounts"]
            .as_array()
            .filter(|ids| ids.len() <= MAXIMUM_ORDER)
            .ok_or_else(invalid_request)?
            .iter()
            .map(|id| id.as_str().map(identity).ok_or_else(invalid_request))
            .collect::<Result<Vec<_>, _>>()?;
        let unique: BTreeSet<_> = requested.iter().collect();
        if unique.len() != requested.len() {
            return Err(invalid_request());
        }
        self.registry
            .write(|store| {
                let records = accounts(store)?;
                let visible = visible_accounts(&records, context);
                let first = requested
                    .iter()
                    .map(|id| records.get(id).filter(|record| record.visible(context)))
                    .collect::<Option<Vec<_>>>();
                let Some(first) = first else {
                    return Ok(Err(OperationFailure {
                        code: "accountNotFound".into(),
                        details: None,
                    }));
                };
                let rest = visible.into_iter().filter(|(id, _)| !unique.contains(id));
                for (position, record) in first
                    .into_iter()
                    .chain(rest.map(|(_, record)| record))
                    .enumerate()
                {
                    let position = i64::try_from(position).map_err(|_| Error::Overloaded)?;
                    if record.position != Some(position) {
                        record.edit(store, &[("position", position.into())])?;
                    }
                }
                account_summaries(store, context, &self.account_databases)
                    .map(|rows| Ok(Value::Array(rows)))
            })
            .map_err(|_| provider_failure())?
    }
}

#[cfg(feature = "service-runtime")]
impl ControlHost {
    pub(super) fn set_account_enabled(
        &mut self,
        request: &Request,
        context: Session<'_>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(String, bool, Value), OperationFailure> {
        use super::{account_access, records::account_summary};
        use crate::service::{self, Authentication};
        super::Version::CURRENT
            .negotiate(request.header.version)
            .map_err(refusal)?;
        service::check_availability(
            self.ready,
            request.deadline.is_some_and(|deadline| deadline <= now),
        )
        .map_err(refusal)?;
        let key = request
            .header
            .account_id
            .as_deref()
            .map(identity)
            .ok_or_else(|| refusal(Failure::AccountRequired))?;
        if self.ownership.is_none() {
            return Err(refusal(Failure::UnsupportedOperation));
        }
        let enabled = request.payload["enabled"]
            .as_bool()
            .ok_or_else(invalid_request)?;
        let changing = self.transition_active(&key);
        self.registry
            .write(|store| {
                let Some(mut record) = accounts(store)?
                    .remove(&key)
                    .filter(|record| record.visible(context))
                else {
                    return Ok(Err(refusal(Failure::NotAuthorized)));
                };
                if let Err(error) = service::route_control(
                    request.operation.as_bytes(),
                    account_access(request, &record, false),
                ) {
                    return Ok(Err(refusal(error)));
                }
                if record.authentication() == Authentication::Erasing {
                    return Ok(Err(refusal(Failure::AccountCleanupPending)));
                }
                if changing {
                    return Ok(Err(refusal(Failure::Overloaded)));
                }
                if record.enabled != enabled {
                    record.edit(store, &[("isEnabled", enabled.into())])?;
                    record.enabled = enabled;
                }
                let summary = account_summary(store, &record, self.account_databases.get(&key));
                Ok(Ok((key, enabled, summary)))
            })
            .map_err(|_| provider_failure())?
    }

    pub(super) fn finish_account_disable(&mut self, key: &str) -> Result<(), OperationFailure> {
        use crate::service_wire::OperationRecovery;
        self.disabling.remove(key);
        let binding = self
            .account_databases
            .get_mut(key)
            .ok_or_else(provider_failure)?;
        binding
            .database
            .write(|store| store.recover_operations(&mut OperationRecovery::default()))
            .map_err(|_| provider_failure())
    }
}

fn invalid_request() -> OperationFailure {
    OperationFailure {
        code: "invalidRequest".into(),
        details: None,
    }
}
