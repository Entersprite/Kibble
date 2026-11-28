#![cfg(all(feature = "storage-host", feature = "service-wire"))]

use kibble_core::{
    service_wire::{Operation, OperationRecovery, RegistryLinkHistory},
    storage::{Database, Error, JournalPage, Limits, OperationBirth, RegistryAccount, Reservation},
};
use std::{
    ffi::CString,
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

const LIMITS: Limits = Limits {
    maximum_age: 600.0,
    journal_bytes: 8192,
    operation_count: 8,
    operation_bytes: 8192,
    legacy_operation_count: 8,
};

#[test]
fn account_commit_and_dispatch_recovery_survive_a_native_reopen() {
    let scratch = Scratch::new();
    let path = scratch.path("account-ü.sqlite");
    let mut writer = Database::open(&path).unwrap();
    writer
        .write(|storage| {
            assert!(
                storage
                    .initialize_account_database(b"first-stream")?
                    .rebuild_media
            );
            storage.reserve(
                Reservation {
                    id: b"send-1",
                    intent: b"send a fixture message",
                    accepted: br#"{"id":"send-1","state":"accepted"}"#,
                    birth: OperationBirth::Legacy,
                },
                LIMITS,
                || 100.0,
                |_| unreachable!("a fresh account has no operations"),
            )?;
            storage.finish(
                b"send-1",
                br#"{"id":"send-1","state":"dispatching"}"#,
                b"",
                LIMITS.operation_bytes,
            )?;
            storage.append_journal(b"first event", true, 8, LIMITS.maximum_age, 100.0)
        })
        .unwrap();
    drop(writer);

    let mut reopened = Database::open(&path).unwrap();
    reopened
        .write(|storage| {
            assert!(
                !storage
                    .initialize_account_database(b"replacement")?
                    .rebuild_media
            );
            storage.recover_operations(&mut OperationRecovery::default())
        })
        .unwrap();
    reopened
        .read(|storage| {
            let end = storage.account_checkpoint(|stream| {
                assert_eq!(stream, b"first-stream");
                Ok(())
            })?;
            assert_eq!(end, 1);
            let mut events = Vec::new();
            let page = storage.read_journal(Some(0), end, 8, |sequence, event| {
                events.push((sequence, event.to_vec()));
                Ok(())
            })?;
            assert_eq!(events, [(1, b"first event".to_vec())]);
            assert_eq!(
                page,
                JournalPage::Replay {
                    delivered: 1,
                    has_more: false
                }
            );
            let mut operation = None;
            storage.operation(b"send-1", |record| {
                operation = Some(Operation::decode(record).map_err(|_| Error::Codec)?);
                Ok(())
            })?;
            assert_eq!(operation.unwrap().state, "unknown");
            Ok(())
        })
        .unwrap();
}

#[test]
fn registry_rolls_back_errors_and_unwinding_before_the_next_write() {
    let scratch = Scratch::new();
    let path = scratch.path("registry.sqlite");
    let mut registry = Database::open(&path).unwrap();
    registry
        .write(|storage| storage.initialize_registry(&mut RegistryLinkHistory::default()))
        .unwrap();
    let account = RegistryAccount {
        id: b"account",
        principal: b"principal",
        identity: b"identity",
    };
    let record = br#"{"id":"account"}"#;
    assert_eq!(
        registry.write(|storage| {
            storage.save_registry_account(&account, record, false, |a, b| a == b)?;
            Err::<(), _>(Error::Conflict)
        }),
        Err(Error::Conflict)
    );
    let aborted = catch_unwind(AssertUnwindSafe(|| {
        let _: Result<(), Error> = registry.write(|storage| {
            storage.save_registry_account(&account, record, false, |a, b| a == b)?;
            panic!("abort a native transaction");
        });
    }));
    assert!(aborted.is_err());
    registry
        .read(|storage| storage.registry_accounts(|_| panic!("uncommitted account remained")))
        .unwrap();
    registry
        .write(|storage| storage.save_registry_account(&account, record, false, |a, b| a == b))
        .unwrap();
    let mut reader = Database::open(&path).unwrap();
    let mut actual = None;
    reader
        .read(|storage| {
            storage.registry_account(account.id, |bytes| {
                actual = Some(bytes.to_vec());
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(actual.as_deref(), Some(record.as_slice()));
}

#[cfg(feature = "service-host")]
#[test]
fn native_queries_are_read_only_and_canonical_account_grants_are_scoped() {
    use chrono::DateTime;
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::{ControlHost, Session},
    };
    use serde_json::json;

    let scratch = Scratch::new();
    let missing = scratch.path("missing.sqlite");
    assert!(Database::open_read_only(&missing).is_err());
    assert!(!scratch.0.join("missing.sqlite").exists());

    let path = scratch.path("registry.sqlite");
    let mut registry = Database::open(&path).unwrap();
    registry
        .write(|storage| {
            storage.initialize_registry(&mut RegistryLinkHistory::default())?;
            let account = RegistryAccount {
                id: "café".as_bytes(),
                principal: "ownér".as_bytes(),
                identity: b"self",
            };
            let record = serde_json::to_vec(&json!({
            "id": "café", "principalID": "ownér", "selfID": "self", "label": "Preview",
            "credentialGeneration": "internal-generation", "isEnabled": false, "isRemoving": false
        })).unwrap();
            storage.save_registry_account(&account, &record, false, |a, b| a == b)
        })
        .unwrap();
    drop(registry);

    let mut host = ControlHost::open(&path, "native-test".into()).unwrap();
    let trusted = Session {
        principal: "owne\u{301}r",
        device: "device",
        session: "session",
        account_grants: &["cafe\u{301}"],
        all_accounts: false,
        can_link: false,
    };
    let request = br#"{"header":{"version":{"major":1,"minor":7},"requestID":"r"},"operation":"listAccounts","payload":{},"all_accounts":true}"#;
    let reply = host.handle(request, trusted, DateTime::UNIX_EPOCH).unwrap();
    let reply = Response::decode(&reply).unwrap();
    let ReplyResult::Success(value) = reply.result else {
        panic!("account listing failed")
    };
    assert_eq!(reply.header.version.minor, 7);
    assert_eq!(value[0]["id"], "café");
    assert_eq!(value[0]["revision"], "initial:café");
    assert!(value[0].get("credentialGeneration").is_none());
    let foreign = Session {
        principal: "foreign",
        all_accounts: true,
        ..trusted
    };
    let bytes = host.handle(request, foreign, DateTime::UNIX_EPOCH).unwrap();
    assert_eq!(
        Response::decode(&bytes).unwrap().result,
        ReplyResult::Success(json!([]))
    );

    let mut reader = Database::open_read_only(&path).unwrap();
    assert!(
        reader
            .write(|storage| storage.remove_registry_account(b"missing", None, |a, b| a == b))
            .is_err()
    );
    reader
        .read(|storage| storage.registry_accounts(|_| Ok(())))
        .unwrap();
}

#[cfg(feature = "service-host")]
#[test]
fn native_event_reads_see_committed_updates_and_fence_account_replacement() {
    use chrono::DateTime;
    use kibble_core::{
        service::Failure,
        service_wire::{
            EventPage, ReplyResult, Response,
            host::{ControlHost, EndpointError, Session},
        },
    };
    use serde_json::json;

    let scratch = Scratch::new();
    let registry_path = scratch.path("registry.sqlite");
    let database_path = scratch.path("account.sqlite");
    let mut registry = Database::open(&registry_path).unwrap();
    registry
        .write(|storage| storage.initialize_registry(&mut RegistryLinkHistory::default()))
        .unwrap();
    let account = RegistryAccount {
        id: b"account",
        principal: b"owner",
        identity: b"self",
    };
    let mut save = |revision: &str| {
        let record = serde_json::to_vec(&json!({
            "id": "account", "principalID": "owner", "selfID": "self", "label": "Preview",
            "credentialGeneration": "internal", "isEnabled": true, "isRemoving": false, "revision": revision
        })).unwrap();
        registry
            .write(|storage| storage.save_registry_account(&account, &record, false, |a, b| a == b))
            .unwrap();
    };
    save("first-binding");

    let mut writer = Database::open(&database_path).unwrap();
    writer
        .write(|storage| storage.initialize_account_database(b"first-stream"))
        .unwrap();
    let mut host = ControlHost::open(&registry_path, "native-test".into()).unwrap();
    host.bind_account("account", &database_path).unwrap();
    let session = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["account"],
        all_accounts: false,
        can_link: false,
    };
    let now = DateTime::UNIX_EPOCH;
    let request = |revision: &str, sequence: Option<u64>| {
        serde_json::to_vec(&json!({
            "header": {"version": {"major": 1, "minor": 0}, "requestID": "r",
                       "accountID": "account", "accountRevision": revision},
            "operation": "readEvents",
            "payload": {"limit": 4, "cursor": sequence.map(|sequence| json!({
                "accountID": "account", "streamID": "first-stream", "sequence": sequence.to_string()
            }))}
        }))
        .unwrap()
    };
    let bytes = host
        .event_page(&request("first-binding", None), session, now)
        .unwrap();
    let initial = EventPage::decode(&bytes).unwrap();
    assert_eq!(initial.checkpoint.sequence, 0);
    assert!(initial.snapshot.is_some());

    let event = br#"{"type":"future","value":{"text":"read after commit"}}"#;
    assert_eq!(
        writer.write(|storage| {
            storage.append_journal(event, true, 8, LIMITS.maximum_age, 100.0)?;
            Err::<(), _>(Error::Conflict)
        }),
        Err(Error::Conflict)
    );
    let resume = request("first-binding", Some(0));
    let bytes = host.event_page(&resume, session, now).unwrap();
    assert!(EventPage::decode(&bytes).unwrap().events.is_empty());

    writer
        .write(|storage| storage.append_journal(event, true, 8, LIMITS.maximum_age, 100.0))
        .unwrap();
    let bytes = host.event_page(&resume, session, now).unwrap();
    let replay = EventPage::decode(&bytes).unwrap();
    assert_eq!(replay.checkpoint.sequence, 1);
    assert_eq!(replay.events[0].event.get().as_bytes(), event);
    assert!(!replay.events[0].is_live_arrival);

    save("replacement-binding");
    assert_eq!(
        host.event_page(&resume, session, now),
        Err(EndpointError::Refused(Failure::StaleAccount))
    );
    let replacement = request("replacement-binding", Some(0));
    assert_eq!(
        host.event_page(&replacement, session, now),
        Err(EndpointError::Refused(Failure::Overloaded))
    );
    let response = host.handle(&replacement, session, now).unwrap();
    assert_eq!(
        Response::decode(&response).unwrap().result,
        ReplyResult::Failure {
            code: "overloaded".into(),
            details: None
        }
    );
}

#[cfg(feature = "service-host")]
#[test]
fn native_policy_updates_require_the_service_lease_and_survive_restart() {
    use chrono::DateTime;
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::{ControlHost, HostOpenError, Session},
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let path = scratch.path("registry.sqlite");
    let mut registry = Database::open(&path).unwrap();
    registry
        .write(|storage| {
            storage.initialize_registry(&mut RegistryLinkHistory::default())?;
            let account = RegistryAccount {
                id: b"account",
                principal: b"owner",
                identity: b"self",
            };
            storage.save_registry_account(
                &account,
                br#"{
                "id":"account","principalID":"owner","selfID":"self","label":"Preview",
                "credentialGeneration":"internal","isEnabled":false,"isRemoving":false
            }"#,
                false,
                |a, b| a == b,
            )
        })
        .unwrap();
    drop(registry);
    let owner = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &[],
        all_accounts: true,
        can_link: false,
    };
    let limited = Session {
        account_grants: &["account"],
        all_accounts: false,
        ..owner
    };
    let request = |operation: &str, account: bool, payload: Value| {
        let mut header = json!({"version": {"major": 1, "minor": 0}, "requestID": "r"});
        if account {
            header["accountID"] = json!("account");
            header["accountRevision"] = json!("initial:account");
        }
        serde_json::to_vec(&json!({"header": header, "operation": operation, "payload": payload}))
            .unwrap()
    };
    let reply = |host: &mut ControlHost, request: &[u8], session: Session<'_>| {
        let bytes = host.handle(request, session, DateTime::UNIX_EPOCH).unwrap();
        Response::decode(&bytes).unwrap().result
    };
    let refusal = |code: &str| ReplyResult::Failure {
        code: code.into(),
        details: None,
    };
    let changed = request(
        "setDefaultPolicy",
        false,
        json!({
            "rule": {"showsPreview": false, "future": {"extra": [true, "retained"]}},
            "expectedRevision": "0"
        }),
    );

    let mut read_only = ControlHost::open(&path, "fixture".into()).unwrap();
    assert_eq!(
        reply(&mut read_only, &changed, owner),
        refusal("unsupportedOperation")
    );
    let mut writer = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    assert!(matches!(
        ControlHost::open_writable(&scratch.0, "fixture".into()),
        Err(HostOpenError::OwnerBusy)
    ));
    assert_eq!(
        reply(&mut writer, &changed, limited),
        refusal("notAuthorized")
    );
    let ReplyResult::Success(defaults) = reply(&mut writer, &changed, owner) else {
        panic!("shared policy update refused")
    };
    assert_eq!(defaults["revision"], "1");
    assert_eq!(
        defaults["settings"]["records"][0]["modifiedAt"],
        "1970-01-01T00:00:00.000Z"
    );

    let edit = |expected: &str| {
        request(
            "setAccountPolicy",
            true,
            json!({
                "settings": {"sharedDefaults": {"showsPreview": true}}, "expectedRevision": expected,
            }),
        )
    };
    assert_eq!(
        reply(&mut writer, &edit("0"), limited),
        refusal("revisionConflict")
    );
    let ReplyResult::Success(personal) = reply(&mut writer, &edit("0:1"), limited) else {
        panic!("personal policy update refused")
    };
    assert_eq!(personal["revision"], "1:1");
    assert_eq!(
        personal["settings"]["sharedDefaults"],
        defaults["settings"]["records"][0]["value"]["rule"]
    );
    assert_eq!(
        reply(&mut writer, &edit("0:1"), limited),
        refusal("revisionConflict")
    );
    writer.shutdown();

    let mut reopened = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    let get = request("getAccountPolicy", true, json!({}));
    assert_eq!(
        reply(&mut reopened, &get, limited),
        ReplyResult::Success(personal)
    );
    let accounts = request("listAccounts", false, json!({}));
    let ReplyResult::Success(visible) = reply(&mut read_only, &accounts, limited) else {
        panic!("account listing failed")
    };
    assert_eq!(visible[0]["policyRevision"], "1:1");
}

#[cfg(feature = "service-host")]
#[test]
fn retained_call_history_paginates_after_reopening_with_an_existing_cursor() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use chrono::{DateTime, Utc};
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::{ControlHost, ProviderDelivery, Session},
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let (path, _) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_790_001_000, 0).unwrap();
    let account_path = scratch.path("service/Y2FjaGU=/service.sqlite");
    let mut writer = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    let provider = writer.open_provider("cache", now).unwrap();
    let record = |id, room, status| {
        serde_json::to_vec(&json!({"type":"messageReceived","message":{
            "id":id,"conversationID":room,"sender":"peer","text":"","threadID":"topic",
            "createdAt":"2026-09-21T14:13:20.123456Z","callStatus":status
        }}))
        .unwrap()
    };
    let a = record("a", "space/one", "started");
    let b = record("b", "space/one", "ended");
    let other = record("other", "space/two", "missed");
    writer
        .commit_provider(
            &provider,
            &ProviderDelivery {
                id: "retained-calls",
                events: &[&a, &b, &other],
                previous_checkpoint: None,
                checkpoint: None,
                is_live: false,
            },
            now,
        )
        .unwrap();
    writer.shutdown();
    drop(writer);

    let mut reader = ControlHost::open(&path, "fixture".into()).unwrap();
    reader.bind_account("cache", &account_path).unwrap();
    let trusted = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: false,
    };
    let mut read = |session, revision, conversation, cursor, limit| {
        let request = json!({"header":{"version":{"major":1,"minor":0},"requestID":"calls",
            "accountID":"cache", "accountRevision":revision},"operation":"readCallHistory",
            "payload":{"query":{"conversationID":conversation,"cursor":cursor,"limit":limit}}});
        let bytes = reader
            .handle(&serde_json::to_vec(&request).unwrap(), session, now)
            .unwrap();
        Response::decode(&bytes).unwrap().result
    };
    let mut scoped = |scope, cursor, limit| read(trusted, "initial:cache", scope, cursor, limit);
    let ReplyResult::Success(first) = scoped(Some("space/one"), None, 1) else {
        panic!("call history failed")
    };
    assert_eq!(first["messages"][0]["id"], "b");
    assert_eq!(first["messages"][0]["callStatus"], "ended");
    let cursor = first["nextCursor"].as_str().unwrap();
    let position: Value = serde_json::from_slice(&STANDARD.decode(cursor).unwrap()).unwrap();
    assert_eq!(
        position,
        json!({"conversationID":"space/one","messageID":"b","time":1790000000.123456})
    );
    // Swift's sorted JSONEncoder escapes slash in its base64 JSON cursor.
    let swift_cursor = STANDARD
        .encode(br#"{"conversationID":"space\/one","messageID":"b","time":1790000000.123456}"#);
    for cursor in [cursor, &swift_cursor] {
        let ReplyResult::Success(next) = scoped(Some("space/one"), Some(cursor), 1) else {
            panic!("call cursor failed")
        };
        assert_eq!(next["messages"][0]["id"], "a");
        assert!(next.get("nextCursor").is_none());
    }
    let ReplyResult::Success(all) = scoped(None, None, 100) else {
        panic!("account call history failed")
    };
    assert_eq!(all["messages"].as_array().unwrap().len(), 3);
    for (scope, cursor, limit) in [
        (None, Some(cursor), 1),
        (None, None, 101),
        (Some("space/one"), Some("bad"), 1),
    ] {
        assert!(
            matches!(scoped(scope, cursor, limit), ReplyResult::Failure { code, .. } if code == "invalidRequest")
        );
    }
    let foreign = Session {
        principal: "someone-else",
        ..trusted
    };
    assert!(
        matches!(read(foreign, "initial:cache", None, None, 1), ReplyResult::Failure { code, .. } if code == "notAuthorized")
    );
    assert!(
        matches!(read(trusted, "older", None, None, 1), ReplyResult::Failure { code, .. } if code == "staleAccount")
    );
}

#[cfg(feature = "service-host")]
#[test]
fn provider_commit_updates_projection_outbox_and_live_stream_atomically() {
    use chrono::{DateTime, Utc};
    use kibble_core::{
        service_wire::{
            EventPage,
            host::{ControlHost, LiveEventPoll, ProviderDelivery, ProviderIngressError, Session},
        },
        storage::MediaProjection,
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let (registry_path, mut database) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_790_000_000, 0).unwrap();
    let trusted = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: false,
    };
    let read = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"read","accountID":"cache","accountRevision":"initial:cache"},"operation":"readEvents","payload":{"limit":3}}"#;
    let mut readonly = ControlHost::open(&registry_path, "native-fixture".into()).unwrap();
    assert!(matches!(
        readonly.open_provider("cache", now),
        Err(ProviderIngressError::Inactive)
    ));
    let mut host = ControlHost::open_writable(&scratch.0, "native-fixture".into()).unwrap();
    let handle = host.open_provider("cache", now).unwrap();
    assert_eq!(host.provider_checkpoint(&handle).unwrap(), None);
    let foreign = Session {
        principal: "other",
        all_accounts: true,
        ..trusted
    };
    assert!(host.open_live_events(read, foreign, now).is_err());
    let live = host.open_live_events(read, trusted, now).unwrap();
    assert_eq!(
        EventPage::decode(&live.initial_page)
            .unwrap()
            .checkpoint
            .sequence,
        0
    );

    let frames: &[&[u8]] = &[
        br#"{"type":"selfIdentified","member":{"id":"self","kind":"human","avatarURL":"https://example.test/me"}}"#,
        br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space","title":"Fixture","members":["self"]}]}"#,
        br#"{"type":"readStateChanged","conversationID":"space/one","lastReadAt":"2026-10-30T09:30:00.123456Z","unread":0}"#,
        br#"{"type":"connectionStateChanged","state":{"type":"connected"}}"#,
    ];
    let delivery = ProviderDelivery {
        id: "bátch",
        events: frames,
        previous_checkpoint: None,
        checkpoint: Some(b""),
        is_live: true,
    };
    let committed = host.commit_provider(&handle, &delivery, now).unwrap();
    let page = EventPage::decode(&committed.page).unwrap();
    assert_eq!(page.checkpoint.sequence, 4);
    assert!(page.events.iter().all(|event| event.is_live_arrival));
    assert!(
        matches!(live.try_next(), LiveEventPoll::Frame(bytes) if bytes.as_ref() == committed.page)
    );
    let duplicate = ProviderDelivery {
        id: "ba\u{301}tch",
        ..delivery
    };
    assert!(
        host.commit_provider(&handle, &duplicate, now)
            .unwrap()
            .replayed
    );
    assert!(matches!(live.try_next(), LiveEventPoll::Pending));
    assert_eq!(host.provider_checkpoint(&handle).unwrap(), Some(vec![]));

    let gap = ProviderDelivery {
        id: "gap",
        events: &[],
        checkpoint: Some(b"next"),
        ..delivery
    };
    assert!(matches!(
        host.commit_provider(&handle, &gap, now),
        Err(ProviderIngressError::Storage(
            Error::ResynchronizationRequired
        ))
    ));
    let broken = ProviderDelivery {
        id: "broken",
        previous_checkpoint: Some(b""),
        checkpoint: Some(b"next"),
        is_live: true,
        events: &[
            br#"{"type":"conversationsChanged","conversations":[]}"#,
            br#"{"type":"membersResolved","members":[{"id":"bad"}]}"#,
        ],
    };
    assert!(matches!(
        host.commit_provider(&handle, &broken, now),
        Err(ProviderIngressError::Storage(Error::Codec))
    ));
    assert_eq!(host.provider_checkpoint(&handle).unwrap(), Some(vec![]));
    assert!(matches!(live.try_next(), LiveEventPoll::Pending));
    let bytes = host.event_page(read, trusted, now).unwrap();
    let snapshot = EventPage::decode(&bytes).unwrap();
    assert_eq!(snapshot.checkpoint.sequence, 4);
    let snapshot: Value = serde_json::from_str(snapshot.snapshot.unwrap().get()).unwrap();
    assert_eq!(snapshot[0]["conversations"][0]["title"], "Fixture");
    assert_eq!(snapshot[2]["state"]["type"], "connected");
    database
        .read(|storage| {
            let mut notifications = 0;
            storage.notifications(b"device", |item| {
                assert_eq!(item.conversation, b"space/one");
                assert!(item.message.is_none() && item.read_position.is_some());
                notifications += 1;
                Ok(())
            })?;
            assert_eq!(notifications, 1);
            let mut indexed = false;
            storage.read_media(
                MediaProjection::VisibleSources {
                    key: br#"{"type":"remoteImage","url":"https://example.test/me"}"#,
                    now: now.timestamp() as f64,
                },
                |_| {
                    indexed = true;
                    Ok(())
                },
            )?;
            assert!(indexed);
            Ok(())
        })
        .unwrap();

    let slow = host.open_live_events(read, trusted, now).unwrap();
    let mut previous = String::new();
    for index in 0..9 {
        let next = index.to_string();
        let batch = ProviderDelivery {
            id: &next,
            previous_checkpoint: Some(previous.as_bytes()),
            checkpoint: Some(next.as_bytes()),
            events: &[br#"{"type":"futureProviderEvent","fields":{"open":true}}"#],
            is_live: true,
        };
        host.commit_provider(&handle, &batch, now).unwrap();
        assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
        previous = next;
    }
    for _ in 0..8 {
        assert!(matches!(slow.try_next(), LiveEventPoll::Frame(_)));
    }
    assert!(matches!(
        slow.try_next(),
        LiveEventPoll::ResynchronizationRequired
    ));
    let invalid_identity = ProviderDelivery {
        id: "wrong-person",
        previous_checkpoint: Some(previous.as_bytes()),
        checkpoint: None,
        is_live: true,
        events: &[br#"{"type":"selfIdentified","member":{"id":"foreign","kind":"human"}}"#],
    };
    assert!(matches!(
        host.commit_provider(&handle, &invalid_identity, now),
        Err(ProviderIngressError::AuthenticationLost)
    ));
    assert!(matches!(live.try_next(), LiveEventPoll::Closed));
    assert!(matches!(
        host.provider_checkpoint(&handle),
        Err(ProviderIngressError::Inactive)
    ));
    let replacement = host.open_provider("cache", now).unwrap();
    host.close_provider(&handle);
    assert_eq!(
        host.provider_checkpoint(&replacement).unwrap(),
        Some(previous.into_bytes())
    );
    let reply: Value =
        serde_json::from_slice(&host.event_page(read, trusted, now).unwrap()).unwrap();
    assert_eq!(reply["snapshot"][2]["state"], json!({"type":"idle"}));
}

#[cfg(feature = "service-host")]
#[test]
fn google_channel_bytes_commit_to_the_provider_journal_before_aid_moves() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use chrono::{DateTime, Utc};
    use kibble_core::{
        channel_host::{Action, Channel, ResponseMode, Step},
        service_wire::{
            EventPage,
            host::{ControlHost, LiveEventPoll, ProviderDelivery, ProviderIngressError, Session},
        },
        storage::{MediaProjection, ProjectionQuery},
    };
    use serde_json::{Value, json};

    fn ticket(step: Step, expected: ResponseMode) -> kibble_core::channel_host::Ticket {
        let Some(Action::Send {
            ticket, response, ..
        }) = step.action
        else {
            panic!("expected provider request");
        };
        assert_eq!(response, expected);
        ticket
    }

    fn frame(aid: i64, event: Value) -> Vec<u8> {
        let payload = json!([[aid, [[event]]]]).to_string();
        format!("{}\n{payload}", payload.encode_utf16().count()).into_bytes()
    }

    let scratch = Scratch::new();
    let (_, mut database) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_790_000_000, 0).unwrap();
    let mut host = ControlHost::open_writable(&scratch.0, "native-google-fixture".into()).unwrap();
    let handle = host.open_provider("cache", now).unwrap();
    let checkpoint = b"existing-recovery-cursor";
    host.commit_provider(
        &handle,
        &ProviderDelivery {
            id: "boot",
            events: &[br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"}]}"#],
            previous_checkpoint: None,
            checkpoint: Some(checkpoint),
            is_live: false,
        },
        now,
    ).unwrap();
    let trusted = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: false,
    };
    let request = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"read","accountID":"cache","accountRevision":"initial:cache"},"operation":"readEvents","payload":{"limit":16}}"#;
    let live = host.open_live_events(request, trusted, now).unwrap();
    let mut channel = Channel::new(10);
    let register = ticket(channel.connect(), ResponseMode::Registration);
    let stream = ticket(
        channel.registered(register, "cache"),
        ResponseMode::OpenStream,
    );
    let ping = ticket(
        channel.opened(stream, 200, Some(br#"[[0,["c","synthetic"]]]"#)),
        ResponseMode::InitialPing,
    );
    assert!(matches!(
        channel.ping_accepted(ping).action,
        Some(Action::Read { .. })
    ));

    let group = json!([["one"]]);
    let message_id = json!([[null, null, null, [null, "thread", group]], "message"]);
    let message = json!([{
        "1":message_id,"2":[["peer"]],"3":"1790000000123456","10":"Hello 🦊 :spark:","14":"client-id",
        "11":[
            [{"1":13,"10":[{"1":"fixture-file","3":"fox.png","4":"image/png","5":[48,32]}]}],
            [{"1":6,"2":0,"3":5,"5":[["peer"],3]}],
            [{"2":6,"3":2,"8":[1]}],
            [{"1":25,"2":9,"3":7,"26":[[{"1":"spark-id","3":"spark","9":"fixture-image"}]]}],
            [{"1":17,"16":[{"1":1,"6":[{"1":[["test-room","https://meet.google.com/test-room"]],
                "2":3,"3":[1790000000,123456789],"4":[1790000060,0]}]}]}]
        ],
        "21":[[["🤝"],2,true]],
        "37":[{"1":[[null,null,null,[null,"other-thread",[null,null,["source"]]]],"source-message"],
            "2":"1790000000123456","5":[["source-user"]," Display Name ","https://example.test/avatar"],
            "6":"Forwarded body","7":[[{"10":[{"1":"forwarded-file","3":"source.txt","4":"text/plain"}]}]],"15":2}]
    }]);
    let event = json!([null, null, 6, [{"6":[message]}], null, null, null, [
        [{"3":[group,"1790000000123456"],"12":3}],
        {"12":83,"extra":{"count":2,"wide":9_007_199_254_740_993i64}},
    ]]);
    let step = channel.receive(stream, &frame(17, event), |arrays| {
        let commit = host
            .commit_google_channel(&handle, "live-1", arrays, now)
            .unwrap();
        let page = EventPage::decode(&commit.page).unwrap();
        let values: Vec<Value> = page
            .events
            .iter()
            .map(|item| serde_json::from_str(item.event.get()).unwrap())
            .collect();
        assert_eq!(page.checkpoint.sequence, 4);
        assert_eq!(values[0]["type"], "messageReceived");
        assert_eq!(values[0]["message"]["id"], "message");
        assert_eq!(
            values[0]["message"]["createdAt"],
            "2026-09-21T14:13:20.123456Z"
        );
        assert_eq!(values[0]["message"]["isReply"], true);
        assert_eq!(values[0]["message"]["localID"], "client-id");
        assert_eq!(
            values[0]["message"]["attachments"],
            json!([{"id":"fixture-file","name":"fox.png","contentType":"image/png","width":48,"height":32}])
        );
        assert_eq!(
            values[0]["message"]["mentions"],
            json!([{"target":{"type":"user","id":"peer"},"start":0,"length":5}])
        );
        assert_eq!(
            values[0]["message"]["content"]["formatting"],
            json!([{"style":"bold","start":6,"length":2}])
        );
        assert_eq!(
            values[0]["message"]["content"]["customEmoji"],
            json!([{"emoji":{"id":"spark-id","shortcode":"spark","imageToken":"fixture-image"},"start":9,"length":7}])
        );
        assert_eq!(
            values[0]["message"]["content"]["forwarded"],
            json!({
                "source":{"id":"source-message","conversation":"dm/source","thread":"other-thread",
                    "sender":"source-user","text":"Forwarded body","createdAt":"2026-09-21T14:13:20.123456Z",
                    "isDeleted":false},
                "senderName":"Display Name","senderAvatarURL":"https://example.test/avatar",
                "mentions":[],"formatting":[],"links":[],
                "attachments":[{"id":"forwarded-file","name":"source.txt","contentType":"text/plain"}]
            })
        );
        assert_eq!(values[0]["message"]["callStatus"], "ended");
        assert_eq!(
            values[0]["message"]["callMetadata"],
            json!({"reference":"test-room","joinURL":"https://meet.google.com/test-room",
                "endedAt":"2026-09-21T14:13:20.123457Z","participantsChangedAt":"2026-09-21T14:14:20.000Z"})
        );
        assert_eq!(
            values[0]["message"]["reactions"],
            json!([{"emoji":"🤝","count":2,"includesMe":true}])
        );
        assert_eq!(values[1]["type"], "readStateChanged");
        assert_eq!(
            values[2],
            json!({
                "12":83,
                "extra":{"count":2,"wide":"9007199254740993"},
                "type":"googlechat.eventType.83"
            })
        );
        true
    });
    assert!(matches!(step.action, Some(Action::Read { .. })));
    assert_eq!(channel.state().highest_processed_aid, 17);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    assert_eq!(
        host.provider_checkpoint(&handle).unwrap().as_deref(),
        Some(checkpoint.as_slice())
    );

    let topic = json!([null, "thread", group]);
    let activity = json!([{"8":[
        {"12":29,"26":[1,["peer"],[null,topic],"1790000000123456"]},
        {"12":36,"33":[group,[true,[
            [null,"1790000000000000",[["peer"]]],
            [null,"0",[["unknown"]]],
        ]]]},
        [{"12":82,"64":[topic,3,1]}],
        [{"12":9,"7":[topic,false]}],
        [{"12":4,"4":[topic,"1790000001123456"]}],
        [{"12":18,"17":[group,[null,4,[2,["1790000060",0]]]]}],
    ]}]);
    let step = channel.receive(stream, &frame(19, activity), |arrays| {
        let commit = host
            .commit_google_channel(&handle, "live-activity", arrays, now)
            .unwrap();
        let page = EventPage::decode(&commit.page).unwrap();
        let values: Vec<Value> = page
            .events
            .iter()
            .map(|item| serde_json::from_str(item.event.get()).unwrap())
            .collect();
        assert_eq!(page.checkpoint.sequence, 10);
        assert_eq!(
            values[0],
            json!({"type":"scopedTypingChanged","activity":{
                "conversationID":"space/one","threadID":"thread","member":"peer",
                "isTyping":true,"version":1_790_000_000_123_456i64
            }})
        );
        assert_eq!(
            values[1],
            json!({"type":"readReceiptsChanged","activity":{
                "conversationID":"space/one","enabled":true,
                "positions":[{"member":"peer","readThrough":"2026-09-21T14:13:20.000000Z"}]
            }})
        );
        assert_eq!(
            values[2]["change"],
            json!({"type":"counted","messages":4,"unread":1})
        );
        assert_eq!(
            values[3]["change"],
            json!({"type":"followed","followed":true})
        );
        assert_eq!(values[4]["change"]["type"], "read");
        assert_eq!(values[5]["muteUntil"], "2026-09-21T14:14:20.000Z");
        true
    });
    assert!(matches!(step.action, Some(Action::Read { .. })));
    assert_eq!(channel.state().highest_processed_aid, 19);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    database
        .read(|storage| {
            for key in [
                br#"{"id":"fixture-file","type":"attachment"}"#.as_slice(),
                br#"{"id":"spark-id","type":"customEmoji"}"#.as_slice(),
                br#"{"id":"forwarded-file","type":"attachment"}"#.as_slice(),
                br#"{"type":"remoteImage","url":"https://example.test/avatar"}"#.as_slice(),
            ] {
                let mut visible = false;
                storage.read_media(
                    MediaProjection::VisibleSources {
                        key,
                        now: now.timestamp() as f64,
                    },
                    |_| {
                        visible = true;
                        Ok(())
                    },
                )?;
                assert!(visible);
            }
            storage.read_projection(ProjectionQuery::Message(b"source-message"), |_| {
                panic!("a forwarded snapshot created a row for the original message")
            })?;
            let thread = storage
                .notification_thread(b"space/one", b"thread", |_| Ok(()))?
                .unwrap();
            assert!(thread.followed);
            assert_eq!(thread.reply_count, 4);
            assert_eq!(thread.unread_count, Some(0));
            Ok(())
        })
        .unwrap();

    let malformed_receipt = br#"{"type":"readReceiptsChanged","activity":{"conversationID":"space/one","enabled":false,"positions":[{"member":"peer","readThrough":"2026-09-21T14:13:20.1234567Z"}]}}"#;
    assert!(matches!(
        host.commit_provider(
            &handle,
            &ProviderDelivery {
                id: "bad-receipt",
                events: &[malformed_receipt],
                previous_checkpoint: Some(checkpoint),
                checkpoint: Some(checkpoint),
                is_live: true,
            },
            now
        ),
        Err(ProviderIngressError::Storage(Error::Codec))
    ));
    assert!(matches!(live.try_next(), LiveEventPoll::Pending));

    let sparse_forward = json!([{
        "1":[[null,null,null,[null,"thread",group]],"pending-forward"],
        "2":[["peer"]],"3":"1790000000123456","11":[[28]]
    }]);
    let read_dependent = json!([{"8":[
        [{"22":[message_id],"12":24}],
        [{"6":[sparse_forward],"12":6}],
        [{"18":[message_id],"12":8}],
    ]}]);
    let reaction_reply = STANDARD
        .decode(concat!(
            "CkgKHgoTIhESBnRocmVhZBoHCgUKA29uZRIHbWVzc2FnZRIICgYKBHBlZXIYwISf0e3/lgNSB0hp",
            "IPCfpoqqAQkKBQoD4q2QEAI="
        ))
        .unwrap();
    let forward_reply = STANDARD.decode(concat!(
        "CpABCiYKEyIREgZ0aHJlYWQaBwoFCgNvbmUSD3BlbmRpbmctZm9yd2FyZBIICgYKBHBlZXIYwISf0e3/lgNSB0hpIPCfpoqqAkkK",
        "KQocIhoSDHNvdXJjZS10b3BpYxoKGggKBnNvdXJjZRIJc291cmNlLWlkEMDl1dDt/5YDMhFhdHRhY2hlZCBzbmFwc2hvdHgC"
    )).unwrap();
    let step = channel.receive(stream, &frame(22, read_dependent), |arrays| {
        assert!(matches!(
            host.commit_google_channel(&handle, "live-2", arrays, now),
            Err(ProviderIngressError::UnsupportedEvent)
        ));
        let decode = |id, host: &mut ControlHost| {
            let reads = host.google_channel_reads(&handle, id, arrays, now).unwrap();
            assert_eq!(reads.len(), 2);
            assert_eq!(reads[0].method(), "list_messages");
            assert_eq!(reads[1].method(), "get_message");
            let reaction = reads[0].decode_response(&reaction_reply).unwrap().unwrap();
            let forward = reads[1].decode_response(&forward_reply).unwrap().unwrap();
            vec![reaction, forward]
        };
        let unrelated = decode("unrelated-prefix", &mut host);
        assert!(matches!(
            host.commit_google_channel_with_readbacks(&handle, "live-2", arrays, unrelated, now),
            Err(ProviderIngressError::UnsupportedEvent)
        ));
        let mut reordered = decode("live-2", &mut host);
        reordered.reverse();
        assert!(matches!(
            host.commit_google_channel_with_readbacks(&handle, "live-2", arrays, reordered, now),
            Err(ProviderIngressError::UnsupportedEvent)
        ));
        assert!(matches!(live.try_next(), LiveEventPoll::Pending));
        let snapshot = EventPage::decode(&host.event_page(request, trusted, now).unwrap()).unwrap();
        assert_eq!(snapshot.checkpoint.sequence, 10);

        let resolved = decode("live-2", &mut host);
        let committed = host
            .commit_google_channel_with_readbacks(&handle, "live-2", arrays, resolved, now)
            .unwrap();
        let page = EventPage::decode(&committed.page).unwrap();
        let events: Vec<Value> = page
            .events
            .iter()
            .map(|event| serde_json::from_str(event.event.get()).unwrap())
            .collect();
        assert_eq!(page.checkpoint.sequence, 13);
        assert_eq!(
            events[0],
            json!({
                "type":"reactionChanged","messageID":"message",
                "reactions":[{"emoji":"⭐","count":2,"includesMe":false}]
            })
        );
        assert_eq!(events[1]["type"], "messageReceived");
        assert_eq!(events[1]["message"]["id"], "pending-forward");
        assert_eq!(
            events[1]["message"]["content"]["forwarded"]["source"]["text"],
            "attached snapshot"
        );
        assert_eq!(events[2]["type"], "messageDeleted");
        true
    });
    assert!(matches!(step.action, Some(Action::Read { .. })));
    assert_eq!(channel.state().highest_processed_aid, 22);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    assert_eq!(
        host.provider_checkpoint(&handle).unwrap().as_deref(),
        Some(checkpoint.as_slice())
    );

    let cleared = json!([{"8":[
        {"12":32,"29":[group,"1790000002123456",1]},
        [{"6":[sparse_forward],"12":6}],
    ]}]);
    let step = channel.receive(stream, &frame(23, cleared), |arrays| {
        let reads = host
            .google_channel_reads(&handle, "clear-before-readback", arrays, now)
            .unwrap();
        let forward = reads[0].decode_response(&forward_reply).unwrap().unwrap();
        let committed = host
            .commit_google_channel_with_readbacks(
                &handle,
                "clear-before-readback",
                arrays,
                vec![forward],
                now,
            )
            .unwrap();
        let page = EventPage::decode(&committed.page).unwrap();
        assert_eq!(page.checkpoint.sequence, 14);
        let [event] = page.events.as_slice() else {
            panic!("the cleared forward must not reach the journal");
        };
        let body: Value = serde_json::from_str(event.event.get()).unwrap();
        assert_eq!(body["type"], "conversationRemoved");
        true
    });
    assert!(matches!(step.action, Some(Action::Read { .. })));
    assert_eq!(channel.state().highest_processed_aid, 23);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));

    let account_changes = json!([{"8":[
        {"12":2},
        {"12":15},
        {"12":70,"57":[group,[4,"priority"]]},
        {"12":71,"57":[group,[1,"ordinary"]]},
        {"12":72,"58":[[[3,null,"priority"]]]},
        {"12":73,"58":[[[3,null,"priority"]]]},
    ]}]);
    let step = channel.receive(stream, &frame(24, account_changes), |arrays| {
        let committed = host
            .commit_google_channel(&handle, "account-changes", arrays, now)
            .unwrap();
        let page = EventPage::decode(&committed.page).unwrap();
        let events: Vec<Value> = page
            .events
            .iter()
            .map(|event| serde_json::from_str(event.event.get()).unwrap())
            .collect();
        let directory = json!({"type":"resourceSyncChanged",
            "syncStatus":{"resource":"directory","phase":"catchingUp"}});
        assert_eq!(
            events,
            vec![
                json!({"type":"historyInvalidated"}),
                directory.clone(),
                json!({"type":"historyInvalidated"}),
                directory,
                json!({"type":"conversationSectionsChanged","conversationID":"space/one"}),
                json!({"type":"googlechat.eventType.71","12":71,"57":[group,[1,"ordinary"]]}),
                json!({"type":"conversationSectionsChanged"}),
                json!({"type":"conversationSectionsChanged","removedSectionID":"priority"}),
            ]
        );
        assert_eq!(page.checkpoint.sequence, 22);
        true
    });
    assert!(matches!(step.action, Some(Action::Read { .. })));
    assert_eq!(channel.state().highest_processed_aid, 24);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));

    let unsupported = json!([{"8":[[{"22":[1],"12":24}]]}]);
    let step = channel.receive(stream, &frame(25, unsupported), |arrays| {
        assert!(matches!(
            host.google_channel_reads(&handle, "malformed-reaction", arrays, now),
            Err(ProviderIngressError::UnsupportedEvent)
        ));
        false
    });
    assert!(matches!(step.action, Some(Action::Terminated(_))));
    assert_eq!(channel.state().highest_processed_aid, 24);
    assert!(matches!(live.try_next(), LiveEventPoll::Pending));
    let snapshot = EventPage::decode(&host.event_page(request, trusted, now).unwrap()).unwrap();
    assert_eq!(snapshot.checkpoint.sequence, 22);
}

#[cfg(feature = "service-host")]
#[test]
fn provider_message_versions_fence_projection_media_outbox_and_live_delivery() {
    use chrono::{DateTime, Utc};
    use kibble_core::{
        service_wire::{
            EventPage,
            host::{ControlHost, LiveEventPoll, ProviderDelivery, Session},
        },
        storage::{ColumnValue, MediaProjection, ProjectionQuery},
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let (_, mut database) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_790_000_000, 0).unwrap();
    let mut host = ControlHost::open_writable(&scratch.0, "native-fixture".into()).unwrap();
    let handle = host.open_provider("cache", now).unwrap();
    let trusted = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: false,
    };
    let read = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"read","accountID":"cache","accountRevision":"initial:cache"},"operation":"readEvents","payload":{"limit":3}}"#;
    let live = host.open_live_events(read, trusted, now).unwrap();
    let message = json!({
        "id": "message", "threadID": "thread", "conversationID": "space/one", "sender": "peer",
        "createdAt": "2026-10-30T09:30:00.123456Z", "text": "Initial",
        "attachments": [{"id":"file","name":"image.png","contentType":"image/png"}]
    });
    let phase = |host: &mut ControlHost, id: &str, previous: Option<&[u8]>, events: Vec<Value>| {
        let frames: Vec<_> = events
            .iter()
            .map(|value| serde_json::to_vec(value).unwrap())
            .collect();
        let frames: Vec<_> = frames.iter().map(Vec::as_slice).collect();
        let page = host
            .commit_provider(
                &handle,
                &ProviderDelivery {
                    id,
                    events: &frames,
                    previous_checkpoint: previous,
                    checkpoint: Some(id.as_bytes()),
                    is_live: true,
                },
                now,
            )
            .unwrap()
            .page;
        EventPage::decode(&page).unwrap()
    };
    let first = phase(
        &mut host,
        "first",
        None,
        vec![
            json!({"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"}]}),
            json!({"type":"messageReceived","message": message}),
        ],
    );
    assert_eq!(first.events.len(), 2);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    let reactions = json!([{"emoji":"👋","includesMe":false,"count":1}]);
    let mut current = message.clone();
    current["text"] = "Newest".into();
    current["editedAt"] = "2026-10-30T09:30:01.123456Z".into();
    let mut stale = message.clone();
    stale["editedAt"] = "2026-10-30T09:30:01.123455Z".into();
    let edits = phase(
        &mut host,
        "edits",
        Some(b"first"),
        vec![
            json!({"type":"reactionChanged","messageID":"message","reactions": reactions}),
            json!({"type":"messageUpdated","message":current}),
            json!({"type":"messageUpdated","message":stale}),
        ],
    );
    assert_eq!(edits.events.len(), 2);
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    let delayed = phase(
        &mut host,
        "stale",
        Some(b"edits"),
        vec![json!({"type":"messageReceived","message":stale})],
    );
    assert_eq!(delayed.checkpoint.sequence, edits.checkpoint.sequence);
    assert!(delayed.events.is_empty() && matches!(live.try_next(), LiveEventPoll::Pending));
    assert_eq!(
        host.provider_checkpoint(&handle).unwrap(),
        Some(b"stale".to_vec())
    );

    let media = || MediaProjection::VisibleSources {
        key: br#"{"id":"file","type":"attachment"}"#,
        now: now.timestamp() as f64,
    };
    database
        .read(|storage| {
            let mut found = false;
            storage.read_projection(ProjectionQuery::Message(b"message"), |mut row| {
                found = true;
                row.visit(|name, cell| {
                    match (name, cell) {
                        (b"text", ColumnValue::Text(text)) => assert_eq!(text, b"Newest"),
                        (b"reactions", ColumnValue::Text(bytes)) => {
                            assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), reactions);
                        }
                        _ => {}
                    }
                    Ok(())
                })
            })?;
            assert!(found);
            let mut found = false;
            storage.read_media(media(), |_| {
                found = true;
                Ok(())
            })?;
            assert!(found);
            Ok(())
        })
        .unwrap();

    let deleted = phase(
        &mut host,
        "deleted",
        Some(b"stale"),
        vec![json!({"type":"messageDeleted","id":"message","conversationID":"space/one"})],
    );
    assert!(matches!(live.try_next(), LiveEventPoll::Frame(_)));
    let obsolete = phase(
        &mut host,
        "obsolete",
        Some(b"deleted"),
        vec![json!({"type":"messageUpdated","message":current})],
    );
    assert_eq!(obsolete.checkpoint.sequence, deleted.checkpoint.sequence);
    assert!(obsolete.events.is_empty() && matches!(live.try_next(), LiveEventPoll::Pending));
    database
        .read(|storage| {
            let mut tombstone = false;
            storage.read_projection(ProjectionQuery::Message(b"message"), |mut row| {
                row.visit(|name, cell| {
                    if name == b"isDeleted" {
                        tombstone = matches!(cell, ColumnValue::Integer(1));
                    }
                    Ok(())
                })
            })?;
            assert!(tombstone);
            storage.read_media(media(), |_| {
                panic!("tombstoned message still conferred a media grant")
            })?;
            let mut alerts = 0;
            storage.notifications(b"device", |notification| {
                assert_eq!(notification.message, Some(b"message".as_slice()));
                alerts += 1;
                Ok(())
            })?;
            assert_eq!(alerts, 1);
            Ok(())
        })
        .unwrap();
}

#[cfg(feature = "service-host")]
fn prepare_native_provider_fixture(scratch: &Scratch) -> (CString, Database) {
    let registry_path = scratch.path("registry.sqlite");
    let mut registry = Database::open(&registry_path).unwrap();
    registry
        .write(|storage| {
            storage.initialize_registry(&mut RegistryLinkHistory::default())?;
            let record = RegistryAccount {
                id: b"cache",
                principal: b"owner",
                identity: b"self",
            };
            storage.save_registry_account(
                &record,
                br#"{
            "id":"cache","principalID":"owner","selfID":"self","label":"Fixture",
            "credentialGeneration":"internal","isEnabled":true,"isRemoving":false
        }"#,
                false,
                |a, b| a == b,
            )
        })
        .unwrap();
    fs::create_dir_all(scratch.0.join("service/Y2FjaGU=")).unwrap();
    let mut database = Database::open(&scratch.path("service/Y2FjaGU=/service.sqlite")).unwrap();
    database
        .write(|storage| {
            storage.initialize_account_database(b"provider-stream")?;
            storage.initialize_notifications(b"device")
        })
        .unwrap();
    (registry_path, database)
}

#[cfg(feature = "service-host")]
#[test]
fn native_link_admission_preserves_reconnect_authority_and_retry_limits() {
    use chrono::{DateTime, Utc};
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::{ControlHost, Session},
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let (path, _) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_790_000_000, 0).unwrap();
    let context = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: true,
    };
    let call = |host: &mut ControlHost, session: Session<'_>, operation, payload: Value| {
        let request = json!({"header":{"version":{"major":1,"minor":0},"requestID":"test-link"},
            "operation":operation,"payload":payload});
        let bytes = host
            .handle(&serde_json::to_vec(&request).unwrap(), session, now)
            .unwrap();
        Response::decode(&bytes).unwrap().result
    };
    let failed = |code: &str| ReplyResult::Failure {
        code: code.into(),
        details: None,
    };
    let begin = |host: &mut ControlHost, session, id: &str, target: Option<&str>| {
        call(
            host,
            session,
            "beginAccountLink",
            json!({"operationID":id,"targetAccountID":target}),
        )
    };
    let mut host = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    let mut reader = ControlHost::open(&path, "fixture".into()).unwrap();
    assert_eq!(
        begin(&mut reader, context, "read-only", None),
        failed("unsupportedOperation")
    );
    let denied = Session {
        account_grants: &[],
        ..context
    };
    assert_eq!(
        begin(&mut host, denied, "no-grant", Some("cache")),
        failed("notAuthorized")
    );
    assert_eq!(
        begin(&mut host, context, "op1:x", None),
        failed("invalidRequest")
    );
    let expired = "op1:1:00112233-4455-6677-8899-AABBCCDDEEFF";
    assert_eq!(
        begin(&mut host, context, expired, None),
        failed("operationExpired")
    );

    let ReplyResult::Success(link) = begin(&mut host, context, "reconnect", Some("cache")) else {
        panic!("reconnect intent was refused");
    };
    let id = link["id"].as_str().unwrap();
    assert_eq!(
        link,
        json!({"id":id,"accountID":"cache","phase":"pendingCapture"})
    );
    assert_eq!(
        begin(&mut host, context, "reconnect", None),
        failed("operationConflict")
    );
    assert_eq!(
        call(&mut host, denied, "getAccountLink", json!({"linkID":id})),
        failed("notAuthorized")
    );
    let another = Session {
        device: "second-device",
        ..context
    };
    assert_eq!(
        call(&mut host, another, "getAccountLink", json!({"linkID":id})),
        failed("notAuthorized")
    );
    for number in 1..8 {
        let id = format!("new-{number}");
        assert!(matches!(
            begin(&mut host, another, &id, None),
            ReplyResult::Success(_)
        ));
    }
    drop(host);
    let mut reopened = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    assert_eq!(
        begin(&mut reopened, another, "too-many", None),
        failed("overloaded")
    );
    assert_eq!(
        begin(&mut reopened, context, "reconnect", Some("cache")),
        ReplyResult::Success(link.clone())
    );
    assert_eq!(
        call(&mut reader, context, "getAccountLink", json!({"linkID":id})),
        ReplyResult::Success(link)
    );
}

#[cfg(feature = "service-runtime")]
#[tokio::test]
async fn native_link_cancel_joins_in_flight_verification_before_retiring_the_candidate() {
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::runtime::{CustodyReport, EmbeddedHost, PendingRequest, RequestContext},
    };
    use serde_json::{Value, json};
    use std::time::Duration;

    let scratch = Scratch::new();
    let owner = EmbeddedHost::open(scratch.0.clone(), "fixture".into()).unwrap();
    owner.enable_account_custody().unwrap();
    let submit = |operation, payload: Value| {
        let frame = serde_json::to_vec(&json!({"header":{"version":{"major":1,"minor":0},
            "requestID":"link-test"},"operation":operation,"payload":payload}))
        .unwrap();
        owner
            .request(
                frame,
                RequestContext {
                    principal: "owner".into(),
                    device: "device".into(),
                    session: "session".into(),
                    grants: Vec::new(),
                    all_accounts: true,
                    can_link: true,
                },
            )
            .unwrap()
    };
    async fn reply(mut result: PendingRequest) -> Value {
        loop {
            if let Some(frame) = result.try_next().unwrap() {
                let reply = Response::decode(&frame.unwrap()).unwrap();
                let ReplyResult::Success(value) = reply.result else {
                    panic!("{reply:?}");
                };
                return value;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    async fn work(owner: &EmbeddedHost) -> Value {
        loop {
            if let Some(work) = owner.next_custody_work().unwrap() {
                return serde_json::to_value(work).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    let report = |packet: &Value, verified: Option<Value>| {
        let packet = json!({"ticket":packet["ticket"],"succeeded":true,"verified":verified});
        let result = serde_json::from_value::<CustodyReport>(packet.clone()).unwrap();
        assert!(owner.report_custody_work(result).unwrap());
        let duplicate = serde_json::from_value::<CustodyReport>(packet).unwrap();
        assert!(!owner.report_custody_work(duplicate).unwrap());
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let link = reply(submit("beginAccountLink", json!({"operationID":"held"}))).await;
        let payload = json!({"linkID":link["id"]});
        let complete = submit("completeAccountLink", payload.clone());
        let verify = work(&owner).await;
        assert_eq!(verify["kind"], "verify");
        let canceled = submit("cancelAccountLink", payload);
        report(
            &verify,
            Some(json!({"selfID":"verified","label":"Fixture"})),
        );
        let discard = work(&owner).await;
        assert_eq!(discard["kind"], "discardStaging");
        report(&discard, None);
        let erase = work(&owner).await;
        assert_eq!(erase["kind"], "eraseGeneration");
        assert_eq!(erase["generation"], verify["intent"]["generation"]);
        report(&erase, None);
        assert_eq!(reply(complete).await["phase"], "canceled");
        assert_eq!(reply(canceled).await["phase"], "canceled");
        assert_eq!(reply(submit("listAccounts", json!({}))).await, json!([]));
    })
    .await
    .unwrap();
}

#[cfg(feature = "service-host")]
#[test]
fn native_message_dispatch_is_single_use_and_late_completion_cannot_replace_recovery() {
    use chrono::{DateTime, Utc};
    use kibble_core::service_wire::{
        ReplyResult, Response,
        host::{CommandOutcome, ControlHost, RequestStart, Session},
    };
    use serde_json::{Value, json};

    let scratch = Scratch::new();
    let (_, mut database) = prepare_native_provider_fixture(&scratch);
    let now = DateTime::<Utc>::from_timestamp(1_893_456_000, 0).unwrap();
    let attachment = json!({"id":"upload","name":"note.txt","contentType":"text/plain"});
    database
        .write(|storage| {
            storage.remember_upload(
                b"upload",
                b"space/fixture",
                &serde_json::to_vec(&attachment).unwrap(),
                now.timestamp() as f64,
                now.timestamp() as f64 + 1.0,
            )
        })
        .unwrap();
    let session = Session {
        principal: "owner",
        device: "device",
        session: "session",
        account_grants: &["cache"],
        all_accounts: false,
        can_link: false,
    };
    let request = |operation: &str, id: &str, text: &str| {
        let mut payload = json!({"operationID": id});
        if operation == "sendCommand" {
            payload["command"] = json!({"type":"sendMessage","conversationID":"space/fixture",
                "text":text,"fixtureExtension":"omitted before provider dispatch"});
        }
        serde_json::to_vec(&json!({
            "header":{"version":{"major":1,"minor":7},"requestID":id,"accountID":"cache","accountRevision":"initial:cache"},
            "operation":operation, "payload":payload
        })).unwrap()
    };
    let send = |id: &str, text: &str| request("sendCommand", id, text);
    let read = |host: &mut ControlHost, id: &str| {
        let bytes = host
            .handle(&request("getOperation", id, ""), session, now)
            .unwrap();
        let ReplyResult::Success(value) = Response::decode(&bytes).unwrap().result else {
            panic!("expected stored receipt")
        };
        value
    };
    let failure = |start: RequestStart, code: &str| {
        let RequestStart::Reply(bytes) = start else {
            panic!("retried effect was dispatched")
        };
        assert_eq!(
            Response::decode(&bytes).unwrap().result,
            ReplyResult::Failure {
                code: code.into(),
                details: None
            }
        );
    };

    let mut host = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    let owner = host.open_provider("cache", now).unwrap();
    let first = send("first", "hello");
    let RequestStart::Dispatch(mut initial) = host.start_request(&first, session, now).unwrap()
    else {
        panic!("missing first provider dispatch")
    };
    assert_eq!(read(&mut host, "first")["state"], "dispatching");
    failure(
        host.start_request(&first, session, now).unwrap(),
        "operationUnknown",
    );
    failure(
        host.start_request(&send("first", "changed"), session, now)
            .unwrap(),
        "operationConflict",
    );
    let command = host
        .take_command(&mut initial, &owner, now)
        .unwrap()
        .into_value();
    assert_eq!(command["text"], "hello");
    assert!(command.get("fixtureExtension").is_none());
    assert!(host.take_command(&mut initial, &owner, now).is_none());
    let bytes = host
        .complete_command(initial, CommandOutcome::Submitted)
        .unwrap();
    let success = Response::decode(&bytes).unwrap();
    assert_eq!(success.header.version.minor, 7);
    assert_eq!(
        success.result,
        ReplyResult::Success(json!({
            "id":"first","state":"succeeded","result":{}
        }))
    );

    let mut with_upload: Value = serde_json::from_slice(&send("expiring-upload", "")).unwrap();
    with_upload["payload"]["command"]["attachments"] = json!([attachment]);
    let bytes = serde_json::to_vec(&with_upload).unwrap();
    let RequestStart::Dispatch(mut expiring) = host.start_request(&bytes, session, now).unwrap()
    else {
        panic!("completed upload refused before it expired")
    };
    let late = now + chrono::TimeDelta::seconds(2);
    assert!(host.take_command(&mut expiring, &owner, late).is_none());
    let bytes = host
        .complete_command(expiring, CommandOutcome::NotSubmitted)
        .unwrap();
    failure(RequestStart::Reply(bytes), "messageNotSent");
    assert_eq!(read(&mut host, "expiring-upload")["state"], "failed");

    let mut pending = Vec::new();
    for index in 0..4 {
        let name = format!("interrupted-{index}");
        let RequestStart::Dispatch(mut dispatch) = host
            .start_request(&send(&name, "pending"), session, now)
            .unwrap()
        else {
            panic!("interactive capacity was exhausted early")
        };
        assert!(host.take_command(&mut dispatch, &owner, now).is_some());
        pending.push(dispatch);
    }
    failure(
        host.start_request(&send("overloaded", "later"), session, now)
            .unwrap(),
        "overloaded",
    );
    host.shutdown();
    let mut reopened = ControlHost::open_writable(&scratch.0, "fixture".into()).unwrap();
    let replacement = reopened.open_provider("cache", now).unwrap();
    let RequestStart::Reply(bytes) = reopened.start_request(&first, session, now).unwrap() else {
        panic!("confirmed send dispatched again after restart")
    };
    assert_eq!(Response::decode(&bytes).unwrap(), success);
    for index in (0..4).rev() {
        let name = format!("interrupted-{index}");
        assert_eq!(read(&mut reopened, &name)["state"], "unknown");
        let bytes = reopened
            .complete_command(pending.pop().unwrap(), CommandOutcome::Submitted)
            .unwrap();
        failure(RequestStart::Reply(bytes), "operationUnknown");
        assert_eq!(read(&mut reopened, &name)["state"], "unknown");
        failure(
            reopened
                .start_request(&send(&name, "pending"), session, now)
                .unwrap(),
            "operationUnknown",
        );
    }

    let RequestStart::Dispatch(mut retry) = reopened
        .start_request(&send("overloaded", "later"), session, now)
        .unwrap()
    else {
        panic!("capacity refusal should not reserve the intent")
    };
    assert!(reopened.take_command(&mut retry, &owner, now).is_none());
    assert!(
        reopened
            .take_command(&mut retry, &replacement, now)
            .is_some()
    );
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("kibble-storage-{}-{sequence}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create SQLite scratch directory: {error}"),
            }
        }
    }

    fn path(&self, name: &str) -> CString {
        CString::new(self.0.join(name).to_str().unwrap()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
