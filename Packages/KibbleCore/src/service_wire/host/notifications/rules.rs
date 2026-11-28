use super::{matches_id, settings};
use crate::storage::Error;
use serde_json::{Value, json};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Delivery {
    Off,
    Passive,
    Banner,
    BannerAndSound,
}

impl Delivery {
    fn decode(value: &Value) -> Option<Self> {
        Some(match value.as_str()? {
            "off" => Self::Off,
            "notificationCenter" => Self::Passive,
            "banner" => Self::Banner,
            "bannerAndSound" => Self::BannerAndSound,
            _ => return None,
        })
    }
}

pub(super) struct Rule {
    delivery: Delivery,
    mentions_only: bool,
    pub shows_preview: bool,
    pub read_receipts: bool,
    pub sound: Value,
}

impl Rule {
    pub fn resolve(settings: &Value, conversation: &Value) -> Result<Self, Error> {
        if settings["schemaVersion"] != settings::SCHEMA_VERSION
            || !settings::has_unique_scopes(settings).map_err(|_| Error::Codec)?
        {
            return Err(Error::Codec);
        }
        let records = settings["records"].as_array().ok_or(Error::Codec)?;
        let find = |scope: &str, select: fn(&Value, &str) -> bool, id: &str| {
            records.iter().find_map(|record| {
                let target = &record["scope"];
                let value = &record["value"];
                (target["type"] == scope && select(target, id) && value["type"] == "rule")
                    .then_some(&value["rule"])
            })
        };
        let conversation_id = conversation["id"].as_str().ok_or(Error::Codec)?;
        let section = match conversation["kind"].as_str() {
            Some("directMessage") => "directMessages",
            Some("groupDirectMessage") => "groupChats",
            Some("space") => "spaces",
            Some("appDirectMessage") => "apps",
            Some("meetChat") => "meetChats",
            _ => "other",
        };
        let meet_preset = json!({"delivery":"off"});
        let chain = [
            find(
                "conversation",
                |scope, id| matches_id(&scope["conversationID"], id),
                conversation_id,
            ),
            find(
                "section",
                |scope, id| matches_id(&scope["section"], id),
                section,
            ),
            (section == "meetChats").then_some(&meet_preset),
            find("global", |_, _| true, ""),
            settings.get("sharedDefaults"),
        ];
        let delivery = chain.iter().enumerate().find_map(|(index, rule)| {
            Delivery::decode(&(*rule)?["delivery"]).map(|delivery| (index, delivery))
        });
        let notify =
            chain.iter().enumerate().find_map(|(index, rule)| {
                match (*rule)?["notifyAbout"].as_str()? {
                    "mentions" => Some((index, true)),
                    "allMessages" => Some((index, false)),
                    _ => None,
                }
            });
        let delivery = match delivery {
            Some((decision, Delivery::Off))
                if notify.is_some_and(|(override_index, _)| override_index < decision) =>
            {
                chain
                    .iter()
                    .flatten()
                    .filter_map(|rule| Delivery::decode(&rule["delivery"]))
                    .find(|delivery| *delivery != Delivery::Off)
                    .unwrap_or(Delivery::BannerAndSound)
            }
            Some((_, delivery)) => delivery,
            None => Delivery::BannerAndSound,
        };
        Ok(Self {
            delivery,
            mentions_only: notify.is_some_and(|(_, mentions)| mentions),
            shows_preview: chain
                .iter()
                .flatten()
                .find_map(|rule| rule["showsPreview"].as_bool())
                .unwrap_or(true),
            read_receipts: chain
                .iter()
                .flatten()
                .find_map(|rule| rule["readReceipts"].as_bool())
                .unwrap_or(true),
            sound: chain
                .iter()
                .flatten()
                .find_map(|rule| rule.get("notificationSound"))
                .cloned()
                .unwrap_or_else(|| json!({"id":"kibble","name":"Kibble"})),
        })
    }

    pub fn delivers(&self, mentions: bool, reply: bool, followed: bool) -> bool {
        self.delivery != Delivery::Off
            && (mentions || (!self.mentions_only && (!reply || followed)))
    }

    pub fn passive(&self) -> bool {
        self.delivery == Delivery::Passive
    }

    pub fn plays_sound(&self) -> bool {
        self.delivery == Delivery::BannerAndSound
    }
}
