use super::{
    Clients, FENCE, Intent, OperationFailure, PreviousHint, Stamp, failure, identity, text,
};
use crate::client_interests;
use serde_json::Value;
#[cfg(feature = "service-runtime")]
use std::collections::BTreeSet;
use std::{
    collections::BTreeMap,
    string::String,
    time::{Duration, Instant},
};
#[cfg(feature = "service-runtime")]
use tokio::sync::watch;

const TTL: Duration = Duration::from_secs(client_interests::TYPING_SECONDS as u64);

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(in crate::service_wire::host) struct Target {
    pub conversation: String,
    pub thread: Option<String>,
}

impl Target {
    pub(super) fn decode(command: &Value) -> Result<Intent, OperationFailure> {
        let id = |raw: &str| {
            if raw.is_empty() || raw.len() > 1024 {
                Err(failure("invalidRequest"))
            } else {
                Ok(identity(raw))
            }
        };
        let conversation = id(text(command, "conversationID")?)?;
        let thread = match command.get("threadID") {
            Some(Value::String(thread)) => Some(id(thread)?),
            None | Some(Value::Null) => None,
            _ => return Err(failure("invalidRequest")),
        };
        let active = command["isTyping"]
            .as_bool()
            .ok_or_else(|| failure("invalidRequest"))?;
        Ok(Intent::Typing(
            Self {
                conversation,
                thread,
            },
            active,
        ))
    }
}

struct Entry {
    stamp: Stamp,
    active: bool,
    claim: Option<(u64, Instant)>,
}

#[derive(Default)]
pub(super) struct Claims(BTreeMap<Target, Entry>);

impl Claims {
    pub(super) fn previous(&self, target: &Target, active: bool) -> Option<PreviousHint> {
        self.0.get(target).map(|entry| PreviousHint {
            sequence: entry.stamp.sequence,
            same_command: entry.active == active,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn can_start(&self, target: &Target) -> bool {
        self.0
            .get(target)
            .is_some_and(|entry| entry.claim.is_some())
            || self
                .0
                .values()
                .filter(|entry| entry.claim.is_some())
                .count()
                < 8
    }

    pub(super) fn apply(
        &mut self,
        target: Target,
        active: bool,
        sequence: u64,
        revision: u64,
        now: Instant,
    ) {
        self.0.insert(
            target,
            Entry {
                stamp: Stamp {
                    sequence,
                    expires: now + FENCE,
                },
                active,
                claim: active.then_some((revision, now + TTL)),
            },
        );
    }

    pub(super) fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        self.0.retain(|_, entry| {
            if entry.claim.is_some_and(|(_, until)| until <= now) {
                entry.claim = None;
                changed = true;
            }
            entry.stamp.expires > now
        });
        changed
    }
}

impl Clients {
    pub(super) fn typing_changed(&mut self) {
        let Some(revision) = client_interests::next_revision(self.typing_revision) else {
            #[cfg(feature = "service-runtime")]
            {
                self.typing = None;
            }
            return;
        };
        self.typing_revision = revision;
        #[cfg(feature = "service-runtime")]
        if let Some(typing) = &self.typing {
            typing.changes.send_replace(revision);
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn watch_typing(&mut self) -> TypingWatch {
        let (changes, revision) = watch::channel(self.typing_revision);
        let (applied, acknowledgement) = watch::channel(Publication::default());
        self.typing = Some(Signals {
            changes,
            acknowledgement,
            withdrawals: BTreeSet::new(),
        });
        TypingWatch { revision, applied }
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn typing_claims(
        &self,
        now: Instant,
    ) -> BTreeMap<Target, u64> {
        let mut claims = BTreeMap::<Target, u64>::new();
        for client in self
            .sessions
            .values()
            .filter(|client| client.lease.as_ref().is_some_and(|lease| lease.active(now)))
        {
            for (target, entry) in &client.interests.typing.0 {
                if let Some((revision, _)) = entry.claim.filter(|(_, until)| *until > now) {
                    claims
                        .entry(target.clone())
                        .and_modify(|current| *current = (*current).max(revision))
                        .or_insert(revision);
                }
            }
        }
        claims
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn retain_typing(
        &mut self,
        mut allowed: impl FnMut(&Target) -> bool,
    ) {
        let mut changed = false;
        for client in self.sessions.values_mut() {
            for (target, entry) in &mut client.interests.typing.0 {
                if entry.claim.is_some() && !allowed(target) {
                    entry.claim = None;
                    changed = true;
                }
            }
        }
        if changed {
            self.typing_changed();
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn typing_policy_changed(
        &mut self,
    ) -> Option<Acknowledgement> {
        let typing = self.typing.as_ref()?;
        if typing.acknowledgement.borrow().issued.is_empty()
            && self.typing_claims(Instant::now()).is_empty()
        {
            return None;
        }
        let applied = typing.acknowledgement.clone();
        self.typing_changed();
        Some(Acknowledgement {
            required: self.typing_revision,
            applied,
        })
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn issued_typing(&self) -> BTreeSet<Target> {
        self.typing
            .as_ref()
            .map(|typing| typing.acknowledgement.borrow().issued.clone())
            .unwrap_or_default()
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn require_typing_stops(
        &mut self,
        targets: impl IntoIterator<Item = Target>,
    ) {
        if let Some(typing) = &mut self.typing {
            typing.withdrawals.extend(targets);
        }
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn typing_stops(&self) -> BTreeSet<Target> {
        self.typing
            .as_ref()
            .map(|typing| typing.withdrawals.clone())
            .unwrap_or_default()
    }

    #[cfg(feature = "service-runtime")]
    pub(in crate::service_wire::host) fn confirm_typing_stop(&mut self, target: &Target) {
        if let Some(typing) = &mut self.typing {
            typing.withdrawals.remove(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_claim_still_fences_old_typing_packets() {
        let now = Instant::now();
        let target = Target {
            conversation: "space/example".into(),
            thread: Some("topic".into()),
        };
        let mut claims = Claims::default();
        claims.apply(target.clone(), true, 9, 1, now);
        assert!(!claims.expire(now + TTL - Duration::from_millis(1)));
        assert!(claims.expire(now + TTL));
        assert_eq!(
            client_interests::hint(8, claims.previous(&target, true), claims.len()),
            client_interests::Hint::Ignore
        );
        assert_eq!(
            client_interests::hint(9, claims.previous(&target, false), claims.len()),
            client_interests::Hint::Conflict
        );
        assert!(!claims.expire(now + FENCE));
        assert_eq!(claims.len(), 0);
    }
}

#[cfg(feature = "service-runtime")]
pub(super) struct Signals {
    changes: watch::Sender<u64>,
    acknowledgement: watch::Receiver<Publication>,
    // A new permitted claim cannot erase a stop owed to an earlier revocation.
    withdrawals: BTreeSet<Target>,
}

#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) struct TypingWatch {
    pub revision: watch::Receiver<u64>,
    pub applied: watch::Sender<Publication>,
}

#[cfg(feature = "service-runtime")]
#[derive(Default)]
pub(in crate::service_wire::host) struct Publication {
    pub revision: u64,
    pub issued: BTreeSet<Target>,
}

#[cfg(feature = "service-runtime")]
pub(in crate::service_wire::host) struct Acknowledgement {
    required: u64,
    applied: watch::Receiver<Publication>,
}

#[cfg(feature = "service-runtime")]
impl Acknowledgement {
    pub async fn ready(mut self) -> bool {
        self.applied
            .wait_for(|state| state.revision >= self.required)
            .await
            .is_ok()
    }
}
