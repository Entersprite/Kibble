use super::{
    CommandDispatch, ControlHost, Fields, OperationFailure, ProviderHandle, decode_operation,
    failure, has_conversation, operation, provider_failure, refusal, storage_failure,
    store_operation,
};
use crate::{
    operation::State,
    service::Failure,
    service_wire::{
        host::{
            policy::{Privacy, PrivacyRules},
            projection::conversation_unread_mark,
            records::identity,
        },
        parse_deadline,
    },
    storage::Completion,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
};
use tokio::sync::Mutex;

pub(in crate::service_wire::host) enum ScopedMutation {
    Group {
        conversation: String,
        position: i64,
    },
    Topic {
        conversation: String,
        topic: String,
        position: i64,
    },
    TopicUnread {
        conversation: String,
        topic: String,
        mark: Option<i64>,
    },
    Conversation {
        conversation: String,
        action: ConversationAction,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::service_wire::host) enum ConversationAction {
    MarkUnread,
    Hide,
    Block,
    Leave,
    Delete,
}

impl ScopedMutation {
    pub(super) fn decode(command: &Value) -> Result<Option<Self>, OperationFailure> {
        let invalid = |_| failure("invalidRequest");
        let command = Fields::new(command).map_err(invalid)?;
        let kind = command.text("type").map_err(invalid)?;
        if !matches!(
            kind,
            "markRead" | "markThreadRead" | "setThreadUnreadMark" | "conversationAction"
        ) {
            return Ok(None);
        }
        let name = |field| {
            command
                .text(field)
                .ok()
                .filter(|id| (1..=1024).contains(&id.len()))
                .map(String::from)
                .ok_or_else(|| failure("invalidRequest"))
        };
        let date = |field, offset: i64| {
            command
                .optional_text(field)
                .map_err(invalid)?
                .map(|date| {
                    let date = parse_deadline(date).map_err(|_| failure("invalidRequest"))?;
                    let rounded = i64::from(date.timestamp_subsec_nanos() % 1_000 >= 500);
                    Ok(date
                        .timestamp_micros()
                        .saturating_add(rounded)
                        .saturating_add(offset))
                })
                .transpose()
        };
        let conversation = name("conversationID")?;
        let value = match kind {
            "markRead" => Self::Group {
                conversation,
                position: date("upTo", 1)?.ok_or_else(|| failure("invalidRequest"))?,
            },
            "markThreadRead" => Self::Topic {
                conversation,
                topic: name("threadID")?,
                position: date("upTo", 1)?.ok_or_else(|| failure("invalidRequest"))?,
            },
            "conversationAction" => {
                let action = match command.text("action").map_err(invalid)? {
                    "markUnread" => ConversationAction::MarkUnread,
                    "hide" => ConversationAction::Hide,
                    "block" => ConversationAction::Block,
                    "leave" => ConversationAction::Leave,
                    "delete" => ConversationAction::Delete,
                    _ => return Err(refusal(Failure::UnsupportedOperation)),
                };
                Self::Conversation {
                    conversation,
                    action,
                }
            }
            _ => Self::TopicUnread {
                conversation,
                topic: name("threadID")?,
                mark: date("at", -1)?,
            },
        };
        Ok(Some(value))
    }

    pub fn address(&self) -> (&str, Option<&str>) {
        match self {
            Self::Group { conversation, .. } | Self::Conversation { conversation, .. } => {
                (conversation, None)
            }
            Self::Topic {
                conversation,
                topic,
                ..
            }
            | Self::TopicUnread {
                conversation,
                topic,
                ..
            } => (conversation, Some(topic)),
        }
    }

    fn requires_receipt_consent(&self) -> bool {
        !matches!(
            self,
            Self::TopicUnread { mark: Some(_), .. } | Self::Conversation { .. }
        )
    }
}

#[derive(Default)]
pub(in crate::service_wire::host) struct MutationLanes {
    pending: BTreeMap<String, Weak<()>>,
    scopes: BTreeMap<(String, Option<String>), Weak<Mutex<()>>>,
}

impl MutationLanes {
    pub(super) fn admit(
        &mut self,
        id: &str,
        mutation: ScopedMutation,
        permit: &Arc<()>,
    ) -> Result<PendingMutation, OperationFailure> {
        self.pending.retain(|_, permit| permit.strong_count() != 0);
        if self.pending.contains_key(id) {
            return Err(failure("operationUnknown"));
        }
        self.pending.insert(id.into(), Arc::downgrade(permit));
        let (conversation, topic) = mutation.address();
        let lane = self.lane(conversation, topic);
        Ok(PendingMutation { mutation, lane })
    }

    pub(in crate::service_wire::host) fn lane(
        &mut self,
        conversation: &str,
        topic: Option<&str>,
    ) -> Arc<Mutex<()>> {
        self.scopes.retain(|_, scope| scope.strong_count() != 0);
        let slot = self
            .scopes
            .entry((identity(conversation), topic.map(identity)))
            .or_default();
        slot.upgrade().unwrap_or_else(|| {
            let mutex = Arc::new(Mutex::new(()));
            *slot = Arc::downgrade(&mutex);
            mutex
        })
    }
}

pub(in crate::service_wire::host) struct PendingMutation {
    pub mutation: ScopedMutation,
    pub lane: Arc<Mutex<()>>,
}

pub(in crate::service_wire::host) struct MutationPlan {
    pub member: String,
    pub unread_mark: Option<String>,
}

impl ControlHost {
    pub(in crate::service_wire::host) fn claim_scoped_dispatch(
        &mut self,
        dispatch: &mut CommandDispatch,
        owner: &ProviderHandle,
        mutation: &ScopedMutation,
        now: DateTime<Utc>,
    ) -> Result<MutationPlan, OperationFailure> {
        if !dispatch.belongs_to(owner) || dispatch.command.is_none() {
            return Err(failure("operationUnknown"));
        }
        if dispatch.is_expired(now) {
            return Err(refusal(Failure::DeadlineExceeded));
        }
        let (record, binding) = self
            .provider_binding(owner)
            .map_err(|_| refusal(Failure::Overloaded))?;
        if binding
            .runtime
            .as_ref()
            .is_none_or(|runtime| !runtime.can_dispatch())
        {
            return Err(refusal(Failure::Overloaded));
        }
        let rules = mutation
            .requires_receipt_consent()
            .then(|| PrivacyRules::read(&mut self.registry, &record, Privacy::ReadReceipts))
            .transpose()?;
        let binding = self
            .account_databases
            .get_mut(&owner.account)
            .ok_or_else(provider_failure)?;
        let (conversation, _) = mutation.address();
        let id = &dispatch.operation_id;
        let mark = binding
            .database
            .write(|storage| {
                let mut state = State::Unknown;
                storage.operation(id.as_bytes(), |bytes| {
                    state = State::from_wire(decode_operation(bytes)?.state.as_bytes());
                    Ok(())
                })?;
                if state != State::Accepted {
                    return Ok(Err(failure("operationUnknown")));
                }
                if let Some(rules) = &rules {
                    if !rules.permits(storage, conversation)? {
                        let denied = failure("privacyDenied");
                        return if store_operation(
                            storage,
                            &operation(id, "failed", None, Some(denied.clone())),
                        )? == Completion::Stored
                        {
                            Ok(Err(denied))
                        } else {
                            Ok(Err(failure("operationUnknown")))
                        };
                    }
                } else if !has_conversation(storage, conversation)? {
                    return Ok(Err(failure("invalidRequest")));
                }
                let mark = if matches!(mutation, ScopedMutation::Group { .. }) {
                    conversation_unread_mark(storage, conversation)?
                } else {
                    None
                };
                if store_operation(storage, &operation(id, "dispatching", None, None))?
                    != Completion::Stored
                {
                    return Ok(Err(failure("operationUnknown")));
                }
                Ok(Ok(mark))
            })
            .map_err(storage_failure)??;
        dispatch.command = None;
        Ok(MutationPlan {
            member: record.self_id,
            unread_mark: mark,
        })
    }

    pub(in crate::service_wire::host) fn scoped_dispatch_current(
        &mut self,
        dispatch: &CommandDispatch,
        owner: &ProviderHandle,
        conversation: &str,
        now: DateTime<Utc>,
    ) -> bool {
        if !dispatch.belongs_to(owner) || dispatch.is_expired(now) {
            return false;
        }
        let Ok((_, binding)) = self.provider_binding(owner) else {
            return false;
        };
        binding
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.can_dispatch())
            && binding
                .database
                .read(|storage| has_conversation(storage, conversation))
                .unwrap_or(false)
    }
}
