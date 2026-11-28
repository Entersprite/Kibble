use super::{ConversationRead, ConversationReadKind, Page};
use crate::{
    channel_http::CookieStore,
    service_wire::{
        OperationFailure,
        host::{
            provider::{fields::Fields, media, message},
            records::identity,
        },
    },
    storage::{Error, Storage},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, vec::Vec};

use super::super::{history::transcript, labels::Requests};

impl ConversationRead {
    pub(super) async fn preview(
        &self,
        requests: &mut Requests<'_, '_, impl CookieStore>,
    ) -> Result<Page, OperationFailure> {
        let messages = transcript::preview(
            requests.scope,
            requests.api,
            requests.cookies,
            requests.shutdown.clone(),
            &self.id,
            &self.group,
        )
        .await?;
        let profiles = requests
            .profiles(senders(&messages), None)
            .await
            .map(|profiles| {
                profiles
                    .members
                    .into_values()
                    .map(|profile| profile.member)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Page {
            value: json!({"messages":messages}),
            profiles,
        })
    }

    pub(super) fn register(
        &self,
        storage: &mut Storage<'_>,
        page: &mut Page,
        at: f64,
    ) -> Result<(), Error> {
        match self.kind {
            ConversationReadKind::ConversionConsequences
            | ConversationReadKind::CallAvailability
            | ConversationReadKind::Email
            | ConversationReadKind::WebhookURL(_) => Ok(()),
            ConversationReadKind::Details => {
                let messages = visible_snippets(storage, &mut page.value, at)?;
                media::index_query_messages(storage, &json!({"messages":messages}), at)
            }
            ConversationReadKind::Participants(_)
            | ConversationReadKind::Integrations
            | ConversationReadKind::SearchApps(_) => {
                media::index_query_profiles(storage, &json!({"members":page.profiles}), at)?;
                storage.trim_media_catalog()
            }
            ConversationReadKind::Preview => {
                let rows = page.value["messages"].as_array_mut().ok_or(Error::Codec)?;
                retain_visible(storage, rows)?;
                let senders: BTreeSet<_> = senders(rows).map(identity).collect();
                page.profiles.retain(|profile| {
                    profile["id"]
                        .as_str()
                        .is_some_and(|profile| senders.contains(&identity(profile)))
                });
                page.value["members"] = json!(page.profiles);
                media::index_query_messages(storage, &page.value, at)
            }
        }
    }
}

pub(super) fn visible_snippets<'a>(
    storage: &mut Storage<'_>,
    detail: &'a mut Value,
    at: f64,
) -> Result<&'a [Value], Error> {
    media::index_query_conversation(storage, &detail["conversation"], at)?;
    let messages = detail["previewMessages"]
        .as_array_mut()
        .ok_or(Error::Codec)?;
    retain_visible(storage, messages)?;
    Ok(messages.as_slice())
}

fn retain_visible(storage: &Storage<'_>, messages: &mut Vec<Value>) -> Result<(), Error> {
    let mut visible = Vec::with_capacity(messages.len());
    for row in messages.drain(..) {
        if message::visible_in_query(storage, Fields::new(&row)?)? {
            visible.push(row);
        }
    }
    *messages = visible;
    Ok(())
}

fn senders(messages: &[Value]) -> impl Iterator<Item = &str> {
    messages
        .iter()
        .filter_map(|message| message["sender"].as_str())
        .filter(|id| !id.is_empty() && id.len() <= 1024)
}
