use super::{
    ControlHost, journal, policy, projection,
    records::{Record, accounts, equivalent, identity},
    settings,
};
use crate::{
    service::{Authentication, MAXIMUM_FRAME_BYTES},
    storage::{ColumnValue, Error, Notification, ProjectionQuery, Storage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{boxed::Box, collections::BTreeMap, format, string::String, vec::Vec};

mod rules;

#[derive(Default)]
pub(super) struct Broker {
    registration: Option<Registration>,
    offered: BTreeMap<String, (u64, i64)>,
}

struct Registration {
    device: String,
    wake: Box<dyn Fn() + Send>,
}

impl Broker {
    pub fn device(&self) -> Option<&str> {
        self.registration.as_ref().map(|port| port.device.as_str())
    }

    pub fn wake(&self) {
        if let Some(port) = &self.registration {
            (port.wake)();
        }
    }

    pub fn retire(&mut self, key: &str) {
        self.offered.remove(key);
        self.wake();
    }
}

/// The platform supplies this scope back to the trusted notification port.
/// A replacement provider has a different generation even if its account
/// revision is unchanged.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NotificationTarget {
    pub account: String,
    pub revision: String,
    pub generation: u64,
}

#[derive(Default, Deserialize)]
pub struct NotificationVisibility {
    pub conversation: Option<String>,
    pub thread: Option<String>,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Serialize)]
pub struct NotificationDelivery {
    pub sequence: i64,
    pub frame: Value,
}

#[derive(Serialize)]
pub struct NotificationPoll {
    pub delivery: Option<NotificationDelivery>,
    pub more: bool,
}

impl ControlHost {
    /// Install the trusted device before providers start. The wake callback
    /// only signals new work. It must never synchronously call back into the
    /// executor.
    pub fn register_notifications(
        &mut self,
        device: String,
        wake: impl Fn() + Send + 'static,
    ) -> Result<(), Error> {
        if !self.ready || self.ownership.is_none() {
            return Err(Error::NotAuthorized);
        }
        if device.is_empty() || device.len() > 128 {
            return Err(Error::Invalid);
        }
        if self.notifications.registration.is_some() {
            return Err(Error::Conflict);
        }
        for binding in self
            .account_databases
            .values_mut()
            .filter(|binding| binding.provider.is_some())
        {
            binding
                .database
                .write(|storage| storage.initialize_notifications(device.as_bytes()))?;
        }
        self.notifications.registration = Some(Registration {
            device,
            wake: Box::new(wake),
        });
        self.notifications.wake();
        Ok(())
    }

    pub fn unregister_notifications(&mut self) {
        self.notifications = Broker::default();
    }

    pub fn notification_targets(&mut self) -> Result<Vec<NotificationTarget>, Error> {
        if !self.ready || self.notifications.device().is_none() {
            return Err(Error::NotAuthorized);
        }
        let records = self.registry.read(accounts)?;
        Ok(self
            .account_databases
            .iter()
            .filter_map(|(key, binding)| {
                let generation = binding.provider?;
                let record = records.get(key).filter(|record| {
                    eligible(record) && equivalent(&record.revision, &binding.revision)
                })?;
                Some(NotificationTarget {
                    account: record.id.clone(),
                    revision: record.revision.clone(),
                    generation,
                })
            })
            .collect())
    }

    pub fn next_notification(
        &mut self,
        target: &NotificationTarget,
        visibility: &NotificationVisibility,
    ) -> Result<NotificationPoll, Error> {
        let device = self.notifications.device().ok_or(Error::NotAuthorized)?;
        let key = identity(&target.account);
        let binding = self
            .account_databases
            .get_mut(&key)
            .filter(|binding| {
                binding.provider == Some(target.generation)
                    && equivalent(&binding.revision, &target.revision)
            })
            .ok_or(Error::StaleAccount)?;
        let record = self
            .registry
            .read(|storage| notification_record(storage, &key, target))?;
        #[cfg(feature = "service-runtime")]
        let can_mark_read = binding
            .runtime
            .as_ref()
            .is_some_and(super::runtime::Status::supports_mark_read);
        #[cfg(not(feature = "service-runtime"))]
        let can_mark_read = false;
        let result = binding.database.write(|storage| {
            let mut items = Vec::new();
            let page = storage.notifications(device.as_bytes(), |item| {
                items.push(Item::new(item)?);
                Ok(())
            })?;
            if page.reset {
                return Ok(NotificationPoll {
                    delivery: Some(NotificationDelivery {
                        sequence: page.checkpoint,
                        frame: frame(
                            &self.instance_id,
                            &record,
                            format!("reset:{}", page.checkpoint),
                            "reset",
                            json!({}),
                        )?,
                    }),
                    more: true,
                });
            }

            // Load policy only for a candidate arrival. An invalid policy
            // must not prevent withdrawing a banner already on the device.
            let mut preferences = None;
            for item in &items {
                let message = notification(
                    storage,
                    item,
                    &record,
                    visibility,
                    can_mark_read,
                    &mut preferences,
                    || {
                        self.registry
                            .read(|storage| policy::notification_settings(storage, &record))
                    },
                )?;
                if let Some((operation, payload)) = message {
                    let stream = journal::checkpoint(storage, &target.account)?.stream_id;
                    return Ok(NotificationPoll {
                        delivery: Some(NotificationDelivery {
                            sequence: item.sequence,
                            frame: frame(
                                &self.instance_id,
                                &record,
                                format!("{stream}:{}", item.sequence),
                                operation,
                                payload,
                            )?,
                        }),
                        more: true,
                    });
                }
                storage.acknowledge_notifications(device.as_bytes(), item.sequence)?;
            }
            Ok(NotificationPoll {
                delivery: None,
                more: items.len() == 32,
            })
        })?;
        if let Some(delivery) = &result.delivery {
            self.notifications
                .offered
                .insert(key, (target.generation, delivery.sequence));
        } else {
            self.notifications.offered.remove(&key);
        }
        Ok(result)
    }

    pub fn acknowledge_notification(
        &mut self,
        target: &NotificationTarget,
        sequence: i64,
    ) -> Result<(), Error> {
        let key = identity(&target.account);
        let device = self.notifications.device().ok_or(Error::NotAuthorized)?;
        let binding = self
            .account_databases
            .get_mut(&key)
            .filter(|binding| {
                binding.provider == Some(target.generation)
                    && equivalent(&binding.revision, &target.revision)
            })
            .ok_or(Error::StaleAccount)?;
        self.registry
            .read(|storage| notification_record(storage, &key, target))?;
        if self.notifications.offered.get(&key) != Some(&(target.generation, sequence)) {
            return Err(Error::NotAuthorized);
        }
        binding
            .database
            .write(|storage| storage.acknowledge_notifications(device.as_bytes(), sequence))?;
        self.notifications.offered.remove(&key);
        Ok(())
    }
}

fn eligible(record: &Record) -> bool {
    record.enabled && !record.removing && record.authentication() == Authentication::Available
}

fn notification_record(
    storage: &Storage<'_>,
    key: &str,
    target: &NotificationTarget,
) -> Result<Record, Error> {
    accounts(storage)?
        .remove(key)
        .filter(|record| eligible(record) && equivalent(&record.revision, &target.revision))
        .ok_or(Error::StaleAccount)
}

struct Item {
    sequence: i64,
    conversation: String,
    message: Option<String>,
    position: Option<f64>,
}

impl Item {
    fn new(item: Notification<'_>) -> Result<Self, Error> {
        fn text(bytes: &[u8]) -> Result<String, Error> {
            core::str::from_utf8(bytes)
                .map(String::from)
                .map_err(|_| Error::Codec)
        }
        Ok(Self {
            sequence: item.sequence,
            conversation: text(item.conversation)?,
            message: item.message.map(text).transpose()?,
            position: item.read_position,
        })
    }
}

fn notification(
    storage: &Storage<'_>,
    item: &Item,
    record: &Record,
    visibility: &NotificationVisibility,
    can_mark_read: bool,
    preferences: &mut Option<Value>,
    load: impl FnOnce() -> Result<Value, Error>,
) -> Result<Option<(&'static str, Value)>, Error> {
    if let Some(position) = item.position {
        return Ok(Some((
            "withdraw",
            json!({
                "conversation":item.conversation,
                "upTo":projection::date(ColumnValue::Real(position))?
            }),
        )));
    }
    let Some(id) = &item.message else {
        return Ok(None);
    };
    let Some((message, created_at)) = message(storage, id)? else {
        return Ok(None);
    };
    if message["isDeleted"] == true || !matches_id(&message["conversationID"], &item.conversation) {
        return Ok(None);
    }
    let Some(conversation) = projection::conversation_row(storage, &item.conversation)? else {
        return Ok(None);
    };
    let reply = message["isReply"] == true;
    let thread = required_text(&message["threadID"])?;
    let thread_state = if reply {
        storage.notification_thread(item.conversation.as_bytes(), thread.as_bytes(), |_| Ok(()))?
    } else {
        None
    };
    let read = if reply {
        thread_state.and_then(|thread| thread.read_position)
    } else {
        position(storage, &item.conversation)?
    };
    // Swift Date comparisons use seconds relative to its reference epoch.
    const REFERENCE_EPOCH: f64 = 978_307_200.0;
    if read.is_some_and(|read| read - REFERENCE_EPOCH >= created_at - REFERENCE_EPOCH) {
        return Ok(None);
    }
    let mut me = None;
    storage.read_projection(ProjectionQuery::LocalMember, |mut row| {
        row.visit(|_, cell| {
            if !matches!(cell, ColumnValue::Null) {
                me = Some(projection::text(cell)?.into());
            }
            Ok(())
        })
    })?;
    let me: String = me
        .filter(|id: &String| equivalent(id, &record.self_id))
        .ok_or(Error::Overloaded)?;
    let sender = required_text(&message["sender"])?;
    if preferences.is_none() {
        *preferences = Some(load()?);
    }
    let preferences = preferences.as_ref().ok_or(Error::Codec)?;
    let rule = rules::Rule::resolve(preferences, &conversation)?;
    let mentions_me = message["mentions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|mention| {
            let target = &mention["target"];
            target["type"] == "all" || (target["type"] == "user" && matches_id(&target["id"], &me))
        });
    let visible = visibility
        .conversation
        .as_deref()
        .is_some_and(|id| equivalent(id, &item.conversation))
        && (!reply
            || visibility
                .thread
                .as_deref()
                .is_some_and(|id| equivalent(id, thread)));
    if !message["activity"].is_null()
        || !message["callStatus"].is_null()
        || equivalent(sender, &me)
        || visible
        || visibility.paused
        || !rule.delivers(
            mentions_me,
            reply,
            thread_state.is_some_and(|thread| thread.followed),
        )
    {
        return Ok(None);
    }

    let ids: BTreeMap<_, _> = conversation["members"]
        .as_array()
        .into_iter()
        .flatten()
        .take(14)
        .filter_map(Value::as_str)
        .chain([sender, me.as_str()])
        .map(|id| (identity(id), id.as_bytes()))
        .collect();
    let mut members = Vec::new();
    let ids: Vec<_> = ids.into_values().collect();
    storage.read_projection(ProjectionQuery::NotificationMembers(&ids), |row| {
        members.push(projection::member(row, true)?);
        Ok(())
    })?;
    Ok(Some((
        "post",
        json!({
            "message":message, "conversation":conversation, "members":members, "me":me,
            "accountLabel":record.label, "isPassive":rule.passive(), "playsSound":rule.plays_sound(),
            "showsPreview":rule.shows_preview, "offersMarkRead":can_mark_read && rule.read_receipts && !reply, "sound":rule.sound
        }),
    )))
}

fn message(storage: &Storage<'_>, id: &str) -> Result<Option<(Value, f64)>, Error> {
    let mut result = None;
    storage.read_projection(ProjectionQuery::Message(id.as_bytes()), |mut row| {
        let mut created = None;
        row.visit(|column, cell| {
            if column == b"createdAt" {
                created = Some(real(cell)?);
            }
            Ok(())
        })?;
        result = Some((projection::message(row)?, created.ok_or(Error::Codec)?));
        Ok(())
    })?;
    Ok(result)
}

fn position(storage: &Storage<'_>, conversation: &str) -> Result<Option<f64>, Error> {
    let mut position = None;
    storage.read_projection(
        ProjectionQuery::Conversation(conversation.as_bytes()),
        |mut row| {
            row.visit(|column, cell| {
                if column == b"lastReadAt" && !matches!(cell, ColumnValue::Null) {
                    position = Some(real(cell)?);
                }
                Ok(())
            })
        },
    )?;
    Ok(position)
}

fn real(cell: ColumnValue<'_>) -> Result<f64, Error> {
    match cell {
        ColumnValue::Real(value) if value.is_finite() => Ok(value),
        ColumnValue::Integer(value) => Ok(value as f64),
        _ => Err(Error::Codec),
    }
}

fn matches_id(value: &Value, id: &str) -> bool {
    value.as_str().is_some_and(|value| equivalent(value, id))
}

fn required_text(value: &Value) -> Result<&str, Error> {
    value.as_str().ok_or(Error::Codec)
}

fn frame(
    service: &str,
    record: &Record,
    id: String,
    operation: &str,
    payload: Value,
) -> Result<Value, Error> {
    let frame = json!({
        "service":service, "account":record.id, "revision":record.revision,
        "deliveryID":id, "operation":operation, "payload":payload
    });
    if serde_json::to_vec(&frame).map_err(|_| Error::Codec)?.len() > MAXIMUM_FRAME_BYTES {
        return Err(Error::FrameTooLarge);
    }
    Ok(frame)
}

#[cfg(test)]
mod tests;
