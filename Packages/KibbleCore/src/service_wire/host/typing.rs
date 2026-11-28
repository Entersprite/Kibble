use super::{
    Binding, ControlHost, EndpointError, Header, ProviderHandle, Request, RequestStart, Session,
    clients::{Acknowledgement, TypingTarget},
    encode_reply,
    policy::{Privacy, PrivacyRules},
    provider_failure,
    records::{Record, accounts, equivalent, identity},
    refusal,
};
use crate::{service::Failure, storage::Database};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
    vec::Vec,
};

pub(super) fn is_policy_write(request: &Request) -> bool {
    matches!(
        request.operation.as_str(),
        "setAccountPolicy" | "setDefaultPolicy"
    )
}

impl ControlHost {
    pub(super) fn start_policy_update(
        &mut self,
        request: Request,
        context: Session<'_>,
        now: DateTime<Utc>,
    ) -> Result<RequestStart, EndpointError> {
        let policy = match self.execute(&request, context, now) {
            Ok(policy) => policy,
            Err(error) => return encode_reply(request.header, Err(error)).map(RequestStart::Reply),
        };
        let records = match self.registry.read(accounts) {
            Ok(records) => records,
            Err(_) => {
                return encode_reply(request.header, Err(provider_failure()))
                    .map(RequestStart::Reply);
            }
        };
        let account = request.header.account_id.as_deref().map(identity);
        let mut pending = Vec::new();
        for (key, binding) in &mut self.account_databases {
            if account.as_ref().is_some_and(|account| account != key) {
                continue;
            }
            let Some(record) = records.get(key).filter(|record| {
                equivalent(&record.principal, context.principal)
                    && equivalent(&record.revision, &binding.revision)
            }) else {
                continue;
            };
            if let Some(wait) = binding.clients.typing_policy_changed() {
                refresh(binding, &mut self.registry, record);
                pending.push(wait);
            }
        }
        if pending.is_empty() {
            return encode_reply(request.header, Ok(policy)).map(RequestStart::Reply);
        }
        let room = Duration::from_secs(5);
        let timeout = request.deadline.map_or(room, |deadline| {
            room.min(
                (deadline - super::runtime::now())
                    .to_std()
                    .unwrap_or_default(),
            )
        });
        Ok(RequestStart::WaitTypingPolicy(PolicyTypingWait {
            header: request.header,
            policy,
            pending,
            timeout,
        }))
    }

    pub(super) fn desired_typing(&mut self, provider: &ProviderHandle) -> Option<TypingPlan> {
        let (record, _) = self.provider_binding(provider).ok()?;
        let binding = self.account_databases.get_mut(&provider.account)?;
        let claims = refresh(binding, &mut self.registry, &record);
        Some(TypingPlan {
            claims,
            withdrawals: binding.clients.typing_stops(),
        })
    }

    pub(super) fn confirm_typing_stop(&mut self, provider: &ProviderHandle, target: &TypingTarget) {
        if let Some(binding) = self
            .account_databases
            .get_mut(&provider.account)
            .filter(|binding| binding.provider == Some(provider.ticket))
        {
            binding.clients.confirm_typing_stop(target);
        }
    }
}

pub(super) struct TypingPlan {
    pub claims: BTreeMap<TypingTarget, u64>,
    pub withdrawals: BTreeSet<TypingTarget>,
}

fn refresh(
    binding: &mut Binding,
    registry: &mut Database,
    record: &Record,
) -> BTreeMap<TypingTarget, u64> {
    let mut claims = binding.clients.typing_claims(Instant::now());
    let issued = binding.clients.issued_typing();
    if claims.is_empty() && issued.is_empty() {
        return claims;
    }
    let conversations = PrivacyRules::read(registry, record, Privacy::Typing)
        .ok()
        .and_then(|rules| {
            binding
                .database
                .read(|storage| {
                    let mut conversations = BTreeMap::new();
                    for target in claims.keys().chain(&issued) {
                        conversations
                            .entry(target.conversation.clone())
                            .or_insert_with(|| {
                                rules
                                    .permits(storage, &target.conversation)
                                    .unwrap_or(false)
                            });
                    }
                    Ok(conversations)
                })
                .ok()
        })
        .unwrap_or_default();
    let allowed = |target: &TypingTarget| {
        conversations
            .get(&target.conversation)
            .copied()
            .unwrap_or(false)
    };
    claims.retain(|target, _| allowed(target));
    binding.clients.retain_typing(allowed);
    binding
        .clients
        .require_typing_stops(issued.into_iter().filter(|target| !allowed(target)));
    claims
}

/// Completion of a canonical policy write waits for targeted typing effects.
pub struct PolicyTypingWait {
    header: Header,
    policy: Value,
    pending: Vec<Acknowledgement>,
    timeout: Duration,
}

impl PolicyTypingWait {
    pub(crate) fn withhold(self) -> Result<Vec<u8>, EndpointError> {
        encode_reply(self.header, Err(refusal(Failure::Overloaded)))
    }

    pub(super) async fn finish(self) -> Result<Vec<u8>, EndpointError> {
        let outcome = tokio::time::timeout(self.timeout, async {
            for target in self.pending {
                if !target.ready().await {
                    return Err(refusal(Failure::Overloaded));
                }
            }
            Ok(self.policy)
        })
        .await
        .unwrap_or_else(|_| Err(refusal(Failure::DeadlineExceeded)));
        encode_reply(self.header, outcome)
    }
}
