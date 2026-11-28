use super::*;
use crate::{
    service_wire::{
        RegistryLinkHistory,
        host::{ProviderDelivery, ProviderHandle},
    },
    storage::{Database, RegistryAccount},
};
use chrono::{DateTime, Utc};
use std::{
    ffi::CString,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};

#[test]
fn notifications_consume_only_canonical_arrivals_and_fence_acks_to_the_binding() {
    let directory = Directory::new();
    let mut host = ControlHost::open_writable(&directory.0, "installation".into()).unwrap();
    let provider = host.open_provider("cache", now()).unwrap();
    commit(
        &mut host,
        &provider,
        "seed",
        false,
        &[
            json!({"type":"selfIdentified","member":{"id":"self","kind":"human","displayName":"Me"}}),
            json!({"type":"membersResolved","members":[{"id":"peer","kind":"human","displayName":"Peer"}]}),
            json!({"type":"conversationsChanged","conversations":[
                {"id":"space/room","kind":"space","members":["self","peer"]}
            ]}),
        ],
    );
    commit(
        &mut host,
        &provider,
        "before-device",
        true,
        &[message("existing", "peer", false, false)],
    );
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = wakes.clone();
    host.register_notifications("desktop".into(), move || {
        counter.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    let target = host.notification_targets().unwrap().pop().unwrap();
    let inactive = NotificationVisibility::default();
    assert!(
        host.next_notification(&target, &inactive)
            .unwrap()
            .delivery
            .is_none()
    );

    commit(
        &mut host,
        &provider,
        "arrivals",
        true,
        &[
            message("own-echo", "self", false, false),
            message("hidden-reply", "peer", true, false),
            message("mention", "peer", true, true),
        ],
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    let first = host
        .next_notification(&target, &inactive)
        .unwrap()
        .delivery
        .unwrap();
    assert_eq!(first.sequence, 4);
    assert_eq!(first.frame["operation"], "post");
    assert_eq!(first.frame["account"], "cache");
    assert_eq!(first.frame["revision"], "initial:cache");
    assert_eq!(first.frame["payload"]["message"]["id"], "mention");
    assert_eq!(
        first.frame["payload"]["members"].as_array().unwrap().len(),
        2
    );
    assert_eq!(first.frame["payload"]["offersMarkRead"], false);
    assert_eq!(first.frame["payload"]["playsSound"], true);
    assert_eq!(
        host.acknowledge_notification(&target, 3),
        Err(Error::NotAuthorized)
    );
    let again = host
        .next_notification(&target, &inactive)
        .unwrap()
        .delivery
        .unwrap();
    assert_eq!(again.frame, first.frame);

    host.close_provider(&provider);
    assert_eq!(wakes.load(Ordering::Relaxed), 3);
    assert!(host.notification_targets().unwrap().is_empty());
    assert_eq!(
        host.acknowledge_notification(&target, first.sequence),
        Err(Error::StaleAccount)
    );
    let replacement = host.open_provider("cache", now()).unwrap();
    let resumed = host.notification_targets().unwrap().pop().unwrap();
    assert_ne!(resumed.generation, target.generation);
    let outstanding = host
        .next_notification(&resumed, &inactive)
        .unwrap()
        .delivery
        .unwrap();
    assert_eq!(outstanding.frame, first.frame);
    host.acknowledge_notification(&resumed, outstanding.sequence)
        .unwrap();

    commit(
        &mut host,
        &replacement,
        "screen",
        true,
        &[message("seen", "peer", false, false)],
    );
    let visible = NotificationVisibility {
        conversation: Some("space/room".into()),
        ..Default::default()
    };
    assert!(
        host.next_notification(&resumed, &visible)
            .unwrap()
            .delivery
            .is_none()
    );
    assert!(
        host.next_notification(&resumed, &inactive)
            .unwrap()
            .delivery
            .is_none()
    );
    let prior = wakes.load(Ordering::Relaxed);
    commit(
        &mut host,
        &replacement,
        "duplicate",
        true,
        &[message("seen", "peer", false, false)],
    );
    assert_eq!(wakes.load(Ordering::Relaxed), prior);
    commit(
        &mut host,
        &replacement,
        "read",
        false,
        &[json!({
            "type":"readStateChanged","conversationID":"space/room","lastReadAt":"2026-08-01T10:00:01.001Z","unread":0,
        })],
    );
    let paused = NotificationVisibility {
        paused: true,
        ..Default::default()
    };
    let withdrawal = host
        .next_notification(&resumed, &paused)
        .unwrap()
        .delivery
        .unwrap();
    assert_eq!(withdrawal.frame["operation"], "withdraw");
    assert_eq!(withdrawal.frame["payload"]["conversation"], "space/room");
    host.acknowledge_notification(&resumed, withdrawal.sequence)
        .unwrap();
}

#[test]
fn delivery_rules_use_the_same_override_order_and_meeting_preset() {
    let rule = |scope, rule| {
        json!({
            "scope":scope,"value":{"type":"rule","rule":rule}
        })
    };
    let settings = json!({
        "schemaVersion":1,
        "records":[
            rule(json!({"type":"global"}), json!({"delivery":"off","readReceipts":false})),
            rule(json!({"type":"conversation","conversationID":"space/room"}),
                json!({"notifyAbout":"mentions","showsPreview":false})),
        ],
        "sharedDefaults":{
            "delivery":"notificationCenter","notificationSound":{"id":"system","name":"System Default"}
        }
    });
    let chosen =
        rules::Rule::resolve(&settings, &json!({"id":"space/room","kind":"space"})).unwrap();
    assert!(chosen.passive());
    assert!(!chosen.plays_sound());
    assert!(!chosen.shows_preview);
    assert!(!chosen.read_receipts);
    assert!(!chosen.delivers(false, false, true));
    assert!(chosen.delivers(true, true, false));
    assert_eq!(chosen.sound["id"], "system");

    let default = json!({"schemaVersion":1,"records":[]});
    let meeting =
        rules::Rule::resolve(&default, &json!({"id":"space/meeting","kind":"meetChat"})).unwrap();
    assert!(!meeting.delivers(true, false, false));

    let mut duplicate = settings;
    let rows = duplicate["records"].as_array_mut().unwrap();
    rows.push(rows[0].clone());
    assert!(matches!(
        rules::Rule::resolve(&duplicate, &json!({"id":"space/room","kind":"space"})),
        Err(Error::Codec)
    ));
}

fn message(id: &str, sender: &str, reply: bool, mention: bool) -> Value {
    let mut row = json!({
        "id":id,"sender":sender,"conversationID":"space/room","threadID":format!("topic-{id}"),
        "createdAt":"2026-08-01T10:00:00.001Z","text":id,"isReply":reply
    });
    if mention {
        row["mentions"] = json!([{"target":{"type":"user","id":"self"},"start":0,"length":1}]);
    }
    json!({"type":"messageReceived","message":row})
}

fn commit(
    host: &mut ControlHost,
    provider: &ProviderHandle,
    id: &str,
    live: bool,
    events: &[Value],
) {
    let events: Vec<_> = events
        .iter()
        .map(|event| serde_json::to_vec(event).unwrap())
        .collect();
    let frames: Vec<_> = events.iter().map(Vec::as_slice).collect();
    host.commit_provider(
        provider,
        &ProviderDelivery {
            id,
            events: &frames,
            previous_checkpoint: None,
            checkpoint: None,
            is_live: live,
        },
        now(),
    )
    .unwrap();
}

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("kibble-notify-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        let mut db =
            Database::open(&CString::new(path.join("registry.sqlite").to_str().unwrap()).unwrap())
                .unwrap();
        db.write(|storage| {
            storage.initialize_registry(&mut RegistryLinkHistory::default())?;
            storage.save_registry_account(
                &RegistryAccount {
                    id: b"cache",
                    principal: b"owner",
                    identity: b"self",
                },
                br#"{"id":"cache","principalID":"owner","selfID":"self","label":"Fixture",
                    "credentialGeneration":"test","isEnabled":true,"isRemoving":false}"#,
                false,
                |left, right| left == right,
            )
        })
        .unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
