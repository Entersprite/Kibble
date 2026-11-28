use super::*;
use core::{ffi::c_char, ptr};

unsafe extern "C" {
    fn sqlite3_open(path: *const c_char, db: *mut *mut c_void) -> i32;
    fn sqlite3_close(db: *mut c_void) -> i32;
    fn sqlite3_limit(db: *mut c_void, category: i32, value: i32) -> i32;
}

const LIMITS: Limits = Limits {
    maximum_age: 60.0,
    journal_bytes: 100,
    operation_count: 5,
    operation_bytes: 32,
    legacy_operation_count: 5,
};

struct TestDb(*mut c_void);

impl TestDb {
    fn blank() -> Self {
        let mut db = ptr::null_mut();
        // SAFETY: the path and out pointer are live for this call.
        assert_eq!(unsafe { sqlite3_open(c":memory:".as_ptr(), &mut db) }, 0);
        Self(db)
    }

    fn open() -> Self {
        let mut db = Self::blank();
        let storage = db.storage();
        for sql in [
            c"CREATE TABLE serviceMetadata (id INTEGER PRIMARY KEY, sequence INTEGER, operationFloor REAL)",
            c"INSERT INTO serviceMetadata VALUES (1, 0, 0)",
            c"CREATE TABLE serviceOperation (id TEXT PRIMARY KEY, request BLOB NOT NULL, value BLOB NOT NULL, expiresAt REAL)",
            c"CREATE TABLE serviceJournal (sequence INTEGER PRIMARY KEY, event BLOB NOT NULL, live INTEGER, recordedAt REAL)",
            c"CREATE TABLE serviceProviderCheckpoint (id INTEGER PRIMARY KEY, checkpoint BLOB, batchID TEXT NOT NULL)",
        ] {
            storage.db.execute(sql, &[]).unwrap();
        }
        db
    }

    fn storage(&mut self) -> Storage<'_> {
        // SAFETY: the exclusive TestDb borrow prevents reuse or close until return.
        unsafe { Storage::borrow(self.0) }.unwrap()
    }

    fn registry() -> Self {
        let mut db = Self::open();
        let storage = db.storage();
        for sql in [
            c"CREATE TABLE connectedAccount (id TEXT PRIMARY KEY, principal TEXT NOT NULL, identity TEXT NOT NULL,
                 record BLOB NOT NULL, UNIQUE(principal, identity))",
            c"CREATE TABLE retiredAccount (id TEXT PRIMARY KEY)",
            c"CREATE TABLE retiredIdentity (principal TEXT NOT NULL, identity TEXT NOT NULL,
                 account TEXT NOT NULL, revision INTEGER NOT NULL, PRIMARY KEY(principal, identity))",
            c"CREATE TABLE registryLifecycle (id INTEGER PRIMARY KEY, removalRevision INTEGER NOT NULL, linkFloor REAL NOT NULL)",
            c"INSERT INTO registryLifecycle VALUES (1, 0, 0)",
            c"CREATE TABLE accountLink (id TEXT PRIMARY KEY, principal TEXT NOT NULL, device TEXT NOT NULL,
                 operation TEXT NOT NULL, record BLOB NOT NULL, phase TEXT, bornAt REAL,
                 UNIQUE(principal, device, operation))",
        ] {
            storage.db.execute(sql, &[]).unwrap();
        }
        db
    }
}

#[test]
fn native_initialization_bootstraps_persistence_and_preserves_the_stream_on_reopen() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    assert_eq!(
        store.initialize_account_database(b"initial"),
        Err(Error::Sqlite(sqlite::MISUSE))
    );
    store.db.execute(c"PRAGMA foreign_keys = ON", &[]).unwrap();
    store.db.execute(c"BEGIN IMMEDIATE", &[]).unwrap();
    assert!(
        store
            .initialize_account_database(b"initial")
            .unwrap()
            .rebuild_media
    );
    store.append_journal(b"{}", true, 50, 100.0, 100.0).unwrap();
    store.initialize_notifications(b"device").unwrap();
    store
        .append_notification(b"room", Some(b"message"), None)
        .unwrap();
    store.db.execute(c"COMMIT", &[]).unwrap();
    store.db.execute(c"BEGIN IMMEDIATE", &[]).unwrap();
    assert!(
        !store
            .initialize_account_database(b"proposed")
            .unwrap()
            .rebuild_media
    );
    {
        let mut query = store
            .db
            .statement(
                c"SELECT sequence, stream FROM serviceMetadata WHERE id = 1",
                &[],
            )
            .unwrap();
        let mut row = query.step().unwrap().unwrap();
        assert_eq!(row.int(0), 1);
        assert_eq!(row.text(1).unwrap(), Some(b"initial".as_slice()));
    }
    store.db.execute(c"COMMIT", &[]).unwrap();
}

#[test]
fn projection_history_and_location_use_different_visibility_rules() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(c"PRAGMA foreign_keys = ON; BEGIN IMMEDIATE")
        .unwrap();
    store.initialize_account_database(b"stream").unwrap();
    store
        .db
        .execute_script(c"
            UPDATE replicaHistory SET epoch = 1;
            INSERT INTO message (id, conversationID, threadID, sender, text, createdAt, replicaHistoryEpoch)
            VALUES ('old', 'room', 'thread', 'sender', 'stale', 1.5, 0),
                   ('pending', 'room', 'thread', 'sender', 'unsent', 2.5, 0),
                   ('a', 'room', 'thread', 'sender', 'first', 3.5, 1),
                   ('b', 'room', 'thread', 'sender', 'second', 3.5, 1);
            INSERT INTO messageDelivery (messageID, localID, state) VALUES ('pending', 'local', 'pending');
        ")
        .unwrap();

    for (limit, expected) in [(-8, &["b"][..]), (10, &["b", "a", "pending"][..])] {
        let mut expected = expected.iter();
        store
            .read_projection(
                ProjectionQuery::RecentHistory {
                    conversation: b"room",
                    limit,
                },
                |mut row| {
                    row.visit(|name, value| {
                        match (name, value) {
                            (b"id", ColumnValue::Text(id)) => {
                                assert_eq!(id, expected.next().unwrap().as_bytes());
                            }
                            (b"createdAt", ColumnValue::Real(date)) => assert!(date >= 2.5),
                            (b"editedAt", ColumnValue::Null) => {}
                            (b"createdAt" | b"editedAt", _) => panic!("date storage type changed"),
                            _ => {}
                        }
                        Ok(())
                    })
                },
            )
            .unwrap();
        assert!(expected.next().is_none());
    }

    store
        .read_projection(ProjectionQuery::Message(b"old"), |_| {
            panic!("unverified message entered the current projection")
        })
        .unwrap();
    let mut found = false;
    store
        .read_projection(ProjectionQuery::MessageLocation(b"old"), |mut row| {
            row.visit(|name, value| {
                assert_eq!(name, b"conversationID");
                assert!(matches!(value, ColumnValue::Text(b"room")));
                found = true;
                Ok(())
            })
        })
        .unwrap();
    assert!(found);
}

#[test]
fn media_versions_require_identical_bytes_and_current_authority() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(c"PRAGMA foreign_keys = ON; BEGIN IMMEDIATE")
        .unwrap();
    store.initialize_account_database(b"stream").unwrap();
    store
        .db
        .execute_script(
            c"
        INSERT INTO conversation (id, kind, notificationLevel) VALUES ('room', 'space', 'default');
        INSERT INTO message (id, conversationID, threadID, sender, text, createdAt)
            VALUES ('message', 'room', 'topic', 'sender', '', 5);
    ",
        )
        .unwrap();
    let origin = MediaOrigin::Message {
        conversation: b"room",
        id: b"message",
    };
    let facts = MediaFacts {
        origin,
        canonical: true,
        created_at: 5.0,
        expiry: 100.0,
        touched_at: 10.0,
    };
    let candidate = |value, new_version| {
        Ok(MediaCandidate {
            key: b"key",
            value,
            new_version,
            remote_image_scheme: None,
        })
    };
    store
        .replace_media_sources(&facts, [candidate(b"initial", b"v1")].into_iter())
        .unwrap();
    store
        .replace_media_sources(&facts, [candidate(b"initial", b"ignored")].into_iter())
        .unwrap();
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v1", 99.0),
        Ok(true)
    );
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"ignored", 99.0),
        Ok(false)
    );
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v1", 100.0),
        Ok(false)
    );
    store
        .replace_media_sources(&facts, [candidate(b"changed", b"v2")].into_iter())
        .unwrap();
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v1", 99.0),
        Ok(false)
    );
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v2", 99.0),
        Ok(true)
    );
    let mut returned = 0;
    store
        .read_media(
            MediaProjection::VisibleSources {
                key: b"key",
                now: 99.0,
            },
            |mut row| {
                row.visit(|name, value| {
                    if name == b"value" {
                        assert!(matches!(value, ColumnValue::Blob(b"changed")));
                    }
                    Ok(())
                })?;
                returned += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(returned, 1);
    let avatar = MediaFacts {
        origin: MediaOrigin::Conversation(b"room"),
        canonical: true,
        created_at: 0.0,
        expiry: 100.0,
        touched_at: 11.0,
    };
    store
        .replace_media_sources(
            &avatar,
            [
                Ok(MediaCandidate {
                    key: b"plain",
                    value: b"http-url",
                    new_version: b"v3",
                    remote_image_scheme: Some(b"http"),
                }),
                Ok(MediaCandidate {
                    key: b"relative",
                    value: b"relative-url",
                    new_version: b"v4",
                    remote_image_scheme: Some(b""),
                }),
                Ok(MediaCandidate {
                    key: b"secure",
                    value: b"https-url",
                    new_version: b"v5",
                    remote_image_scheme: Some(b"HTTPS"),
                }),
            ]
            .into_iter(),
        )
        .unwrap();
    assert_eq!(
        store.is_current_media_source(b"plain", &avatar.origin, b"v3", 99.0),
        Ok(false)
    );
    assert_eq!(
        store.is_current_media_source(b"relative", &avatar.origin, b"v4", 99.0),
        Ok(false)
    );
    assert_eq!(
        store.is_current_media_source(b"secure", &avatar.origin, b"v5", 99.0),
        Ok(true)
    );
    store.db.execute(c"COMMIT", &[]).unwrap();

    store
        .db
        .execute_script(c"BEGIN IMMEDIATE; UPDATE message SET isDeleted = 1;")
        .unwrap();
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v2", 99.0),
        Ok(false)
    );
    store.remove_message_media(b"message", false).unwrap();
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v2", 99.0),
        Ok(true)
    );

    store
        .db
        .execute_script(
            c"BEGIN IMMEDIATE;
        INSERT INTO conversationActionState (id, historyClearedBefore) VALUES ('room', 5);",
        )
        .unwrap();
    assert_eq!(
        store.is_current_media_source(b"key", &facts.origin, b"v2", 99.0),
        Ok(false)
    );
    let wrong = MediaOrigin::Message {
        conversation: b"other",
        id: b"message",
    };
    assert_eq!(
        store.is_current_media_source(b"key", &wrong, b"v2", 1.0),
        Ok(false)
    );
}

#[test]
fn uploaded_attachments_keep_their_scope_expiry_and_capacity() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(c"PRAGMA foreign_keys = ON; BEGIN IMMEDIATE")
        .unwrap();
    store.initialize_account_database(b"stream").unwrap();
    store
        .db
        .execute_script(
            c"
        WITH RECURSIVE counter(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM counter WHERE n < 4096)
        INSERT INTO serviceUploadReference (id, conversationID, value, expiresAt)
        SELECT CAST(n AS TEXT), 'room', X'7B7D', 100 FROM counter;
    ",
        )
        .unwrap();
    assert_eq!(
        store.remember_upload(b"1", b"other", b"{}", 99.0, 200.0),
        Err(Error::Overloaded)
    );
    assert_eq!(
        store.remember_upload(b"1", b"room", b"updated", 99.0, 200.0),
        Ok(())
    );
    assert_eq!(
        store.remember_upload(b"big", b"room", &[0; 65537], 99.0, 200.0),
        Err(Error::FrameTooLarge)
    );
    store
        .uploaded_attachment(b"1", b"room", 100.0, |bytes| {
            assert_eq!(bytes, b"updated");
            Ok(())
        })
        .unwrap();
    store
        .uploaded_attachment(b"2", b"room", 100.0, |_| unreachable!())
        .unwrap();
    store
        .uploaded_attachment(b"1", b"other", 100.0, |_| unreachable!())
        .unwrap();
    assert_eq!(
        store.remember_upload(b"1", b"other", b"other", 100.0, 200.0),
        Ok(())
    );
    store
        .uploaded_attachment(b"1", b"other", 100.0, |bytes| {
            assert_eq!(bytes, b"other");
            Ok(())
        })
        .unwrap();
}

#[test]
fn call_history_uses_scoped_keysets_and_excludes_unconfirmed_rows() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(c"PRAGMA foreign_keys = ON; BEGIN IMMEDIATE")
        .unwrap();
    store.initialize_account_database(b"stream").unwrap();
    store.db.execute_script(c"
        INSERT INTO message (id, conversationID, threadID, sender, text, createdAt, callStatus, isDeleted)
        VALUES ('a', 'room', 'topic', 'peer', '', 1.125, 'started', 0),
               ('b', 'room', 'topic', 'peer', '', 1.125, 'started', 0),
               ('old', 'room', 'topic', 'peer', '', 1, 'started', 0),
               ('outside', 'other', 'topic', 'peer', '', 2, 'started', 0),
               ('deleted', 'room', 'topic', 'peer', '', 3, 'started', 1),
               ('draft', 'room', 'topic', 'peer', '', 4, 'started', 0);
        INSERT INTO messageDelivery (messageID, localID, state) VALUES ('draft', 'draft', 'pending');
    ").unwrap();
    let cases = [
        (None, None, &["outside", "b"][..]),
        (Some(b"room".as_slice()), None, &["b", "a"][..]),
        (
            None,
            Some(CallBefore {
                time: 2.0,
                message: b"outside",
            }),
            &["b", "a"][..],
        ),
        (
            Some(b"room".as_slice()),
            Some(CallBefore {
                time: 1.125,
                message: b"b",
            }),
            &["a", "old"][..],
        ),
    ];
    for (conversation, before, expected) in cases {
        let mut expected = expected.iter();
        store
            .read_projection(
                ProjectionQuery::CallHistory {
                    conversation,
                    before,
                    limit: 1,
                },
                |mut row| {
                    row.visit(|name, value| {
                        if let (b"id", ColumnValue::Text(id)) = (name, value) {
                            assert_eq!(id, expected.next().unwrap().as_bytes());
                        }
                        Ok(())
                    })
                },
            )
            .unwrap();
        assert!(expected.next().is_none());
    }
    assert_eq!(
        store.read_projection(
            ProjectionQuery::CallHistory {
                conversation: None,
                before: Some(CallBefore {
                    time: f64::NAN,
                    message: b"id"
                }),
                limit: 1,
            },
            |_| unreachable!()
        ),
        Err(Error::Invalid)
    );
}

#[test]
fn notification_thread_respects_server_unread_and_recent_replier_order() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(c"PRAGMA foreign_keys = ON; BEGIN IMMEDIATE")
        .unwrap();
    store.initialize_account_database(b"stream").unwrap();
    store.db.execute_script(c"
        UPDATE syncState SET localMemberID = 'self' WHERE id = 1;
        INSERT INTO thread (conversationID, id, messageCount, readPosition) VALUES ('room', 'topic', 15, 1.125);
        INSERT INTO message (id, conversationID, threadID, sender, text, createdAt, isReply, isDeleted)
        VALUES ('root', 'room', 'topic', 'self', '', 1.125, 0, 0),
               ('z', 'room', 'topic', 'z', '', 2.125, 1, 0),
               ('b', 'room', 'topic', 'b', '', 3.125, 1, 0),
               ('a', 'room', 'topic', 'a', '', 3.125, 1, 0),
               ('new', 'room', 'topic', 'self', '', 4.125, 1, 0),
               ('deleted', 'room', 'topic', 'other', '', 5.125, 1, 1);
    ").unwrap();
    let mut repliers = [b"self".as_slice(), b"a", b"b"].into_iter();
    let summary = store
        .notification_thread(b"room", b"topic", |member| {
            assert_eq!(Some(member), repliers.next());
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert!(repliers.next().is_none());
    assert!(summary.followed && summary.unread);
    assert_eq!(summary.reply_count, 15);
    assert_eq!(summary.last_activity, Some(4.125));
    store
        .db
        .execute(c"UPDATE thread SET unreadCount = 0", &[])
        .unwrap();
    assert!(
        !store
            .notification_thread(b"room", b"topic", |_| Ok(()))
            .unwrap()
            .unwrap()
            .unread
    );
    store
        .db
        .execute(c"UPDATE thread SET markedUnreadAt = 2", &[])
        .unwrap();
    assert!(
        store
            .notification_thread(b"room", b"topic", |_| Ok(()))
            .unwrap()
            .unwrap()
            .unread
    );
    assert_eq!(
        store.notification_thread(b"other", b"topic", |_| unreachable!()),
        Ok(None)
    );
}

#[test]
fn future_service_or_projection_versions_do_not_commit_schema_changes() {
    let mut db = TestDb::blank();
    let mut store = db.storage();
    store
        .db
        .execute_script(
            c"PRAGMA foreign_keys = ON;
        CREATE TABLE serviceMetadata (id INTEGER PRIMARY KEY, version INTEGER, stream TEXT);
        INSERT INTO serviceMetadata VALUES (1, 2, 'future');",
        )
        .unwrap();
    store.db.execute(c"BEGIN IMMEDIATE", &[]).unwrap();
    assert_eq!(
        store.initialize_account_database(b"proposed"),
        Err(Error::IncompatibleVersion)
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert!(
        store
            .db
            .statement(
                c"SELECT 1 FROM sqlite_master WHERE name = 'grdb_migrations'",
                &[]
            )
            .unwrap()
            .step()
            .unwrap()
            .is_none()
    );
    store
        .db
        .execute_script(
            c"CREATE TABLE grdb_migrations (identifier TEXT PRIMARY KEY);
        INSERT INTO grdb_migrations VALUES ('v33');",
        )
        .unwrap();
    store.db.execute(c"BEGIN IMMEDIATE", &[]).unwrap();
    assert_eq!(
        store.initialize_account_database(b"proposed"),
        Err(Error::IncompatibleVersion)
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert!(
        store
            .db
            .statement(
                c"SELECT 1 FROM sqlite_master WHERE name = 'conversation'",
                &[]
            )
            .unwrap()
            .step()
            .unwrap()
            .is_none()
    );
}

#[test]
fn registry_policies_compare_both_revisions_and_keep_shared_defaults_when_forgotten() {
    struct NoLegacyLinks;
    impl LegacyLinkCodec for NoLegacyLinks {
        fn inspect(&mut self, _: &[u8]) -> Result<LegacyLinkFields<'_>, Error> {
            panic!("fresh registry has no legacy links")
        }
    }

    let mut db = TestDb::blank();
    let mut storage = db.storage();
    let own = RegistryPolicy::Personal {
        principal: b"owner",
        identity: b"self",
    };
    let defaults = RegistryPolicy::Default {
        principal: b"owner",
    };
    fn accept(_: &[u8]) -> Result<(), Error> {
        Ok(())
    }

    storage.db.execute(c"BEGIN IMMEDIATE", &[]).unwrap();
    storage.initialize_registry(&mut NoLegacyLinks).unwrap();
    assert_eq!(
        storage.write_registry_policy(&own, b"0", b"personal", accept),
        Ok(1)
    );
    assert_eq!(
        storage.write_registry_policy(&defaults, b"0", b"shared", accept),
        Ok(1)
    );
    for stale in [b"1".as_slice(), b"01:1", b"1:0", b"1:01", b"1:1\0"] {
        assert_eq!(
            storage.write_registry_policy(&own, stale, b"new", accept),
            Err(Error::RevisionConflict)
        );
    }
    assert_eq!(
        storage.write_registry_policy(&own, b"stale", b"new", |_| Err(Error::Codec)),
        Err(Error::Codec)
    );
    assert_eq!(
        storage.write_registry_policy(&own, b"1:1", b"new", accept),
        Ok(2)
    );
    storage
        .db
        .execute(
            c"UPDATE personalPolicy SET revision = 9223372036854775807",
            &[],
        )
        .unwrap();
    assert_eq!(
        storage.write_registry_policy(&own, b"9223372036854775807:1", b"new", accept),
        Err(Error::Overloaded)
    );
    storage.forget_registry_policy(b"owner", b"self").unwrap();
    assert_eq!(
        storage.registry_policy(&own, |_| panic!("personal row was forgotten")),
        Ok(0)
    );
    assert_eq!(
        storage.registry_policy(&defaults, |value| {
            assert_eq!(value, b"shared");
            Ok(())
        }),
        Ok(1)
    );
    storage.db.execute(c"COMMIT", &[]).unwrap();
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // SAFETY: no Rust borrow or statement outlives the TestDb owner.
        assert_eq!(unsafe { sqlite3_close(self.0) }, 0);
    }
}

fn intent<'a>(id: &'a [u8], payload: &'a [u8]) -> Reservation<'a> {
    Reservation {
        id,
        intent: payload,
        accepted: b"accepted",
        birth: OperationBirth::Legacy,
    }
}

fn check_value(store: &mut Storage<'_>, id: &[u8], expected: Option<&[u8]>) {
    let mut matched = false;
    store
        .operation(id, |bytes| {
            assert_eq!(Some(bytes), expected);
            matched = true;
            Ok(())
        })
        .unwrap();
    assert_eq!(matched, expected.is_some());
}

#[test]
fn durable_operations_use_the_host_transaction_and_legacy_keys() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    let id = b"operation\0historic";
    assert_eq!(
        store.reserve(intent(id, b"one"), LIMITS, || 100.0, |_| Ok(())),
        Err(Error::Sqlite(sqlite::MISUSE))
    );
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .reserve(
            intent(id, b"one"),
            LIMITS,
            || 100.0,
            |_| panic!("new operation"),
        )
        .unwrap();
    check_value(&mut store, b"operation", Some(b"accepted"));
    assert_eq!(
        store.reserve(intent(b"operation", b"two"), LIMITS, || 100.0, |_| Ok(())),
        Err(Error::Conflict)
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    check_value(&mut store, id, None);
}

#[test]
fn registry_retirement_fences_old_links_and_keeps_account_ids_retired() {
    let mut db = TestDb::registry();
    let mut store = db.storage();
    let account = RegistryAccount {
        id: b"first",
        principal: b"owner",
        identity: b"self",
    };
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .save_registry_account(&account, b"available", false, |_, _| false)
        .unwrap();
    let foreign = RegistryAccount {
        principal: b"another",
        ..account
    };
    assert_eq!(
        store.save_registry_account(&foreign, b"wrong", false, |_, _| false),
        Err(Error::Conflict)
    );
    assert_eq!(store.validate_registry_link(b"owner", b"self", 0), Ok(()));
    store
        .save_registry_account(&account, b"removing", true, |_, _| false)
        .unwrap();
    store
        .save_registry_account(&account, b"removing", true, |_, _| false)
        .unwrap();
    assert_eq!(store.registry_removal_revision(), Ok(1));
    assert_eq!(
        store.validate_registry_link(b"owner", b"self", 0),
        Err(Error::StaleAccount)
    );
    assert_eq!(store.validate_registry_link(b"owner", b"self", 1), Ok(()));
    assert_eq!(store.validate_registry_link(b"owner", b"other", 0), Ok(()));
    store
        .remove_registry_account(b"first", Some(&account), |_, _| false)
        .unwrap();
    assert_eq!(store.registry_removal_revision(), Ok(1));
    assert_eq!(
        store.save_registry_account(&account, b"resurrected", false, |_, _| false),
        Err(Error::Conflict)
    );
    let replacement = RegistryAccount {
        id: b"second",
        ..account
    };
    store
        .save_registry_account(&replacement, b"replacement", false, |_, _| false)
        .unwrap();
    let mut count = 0;
    store
        .registry_accounts(|record| {
            assert_eq!(record, b"replacement");
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 1);
    store.db.execute(c"COMMIT", &[]).unwrap();
}

#[test]
fn registry_link_writes_check_size_and_existing_intent_in_the_transaction() {
    let mut db = TestDb::registry();
    let mut store = db.storage();
    let original = RegistryLink {
        id: b"link",
        principal: b"owner",
        device: b"device",
        operation: b"add",
        record: b"pending",
        phase: b"pendingCapture",
        born_at: None,
    };
    assert_eq!(
        store.save_registry_link(&original, |_| Ok(())),
        Err(Error::Sqlite(sqlite::MISUSE))
    );
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .save_registry_link(&original, |_| panic!("new link"))
        .unwrap();
    let oversized = RegistryLink {
        record: &[0; 16 * 1024 + 1],
        ..original
    };
    assert_eq!(
        store.save_registry_link(&oversized, |_| panic!("oversized link")),
        Err(Error::FrameTooLarge)
    );
    let updated = RegistryLink {
        record: b"verified",
        phase: b"verified",
        ..original
    };
    assert_eq!(
        store.save_registry_link(&updated, |_| Err(Error::Conflict)),
        Err(Error::Conflict)
    );
    store
        .save_registry_link(&updated, |row| {
            assert_eq!(row, b"pending");
            Ok(())
        })
        .unwrap();
    store
        .registry_link(b"link", |row| {
            assert_eq!(row, b"verified");
            Ok(())
        })
        .unwrap();
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    let mut count = 0;
    store
        .registry_links(|_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn registry_link_history_preserves_active_rows_and_applies_principal_budgets() {
    let mut db = TestDb::registry();
    let mut store = db.storage();
    let limits = Limits {
        operation_count: 5,
        operation_bytes: 4 * 16 * 1024,
        legacy_operation_count: 1,
        ..LIMITS
    };
    store.db.execute(c"BEGIN", &[]).unwrap();
    for (id, phase, born_at) in [
        (b"old-done".as_slice(), b"completed".as_slice(), Some(39.0)),
        (b"boundary", b"canceled", Some(40.0)),
        (b"active", b"committed", Some(20.0)),
        (b"legacy", b"completed", None),
    ] {
        let link = RegistryLink {
            id,
            principal: b"owner",
            device: b"device",
            operation: id,
            record: id,
            phase,
            born_at,
        };
        store
            .save_registry_link(&link, |_| panic!("new link"))
            .unwrap();
    }
    let mut pruned = 0;
    store
        .prune_registry_links(limits, 100.0, |id| {
            assert_eq!(id, b"old-done");
            pruned += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(
        store.admit_registry_link(
            b"fresh",
            b"owner",
            OperationBirth::Timed(40.0),
            limits,
            80.0
        ),
        Ok(())
    );
    assert_eq!(
        store.admit_registry_link(b"old", b"owner", OperationBirth::Timed(39.0), limits, 80.0),
        Err(Error::Expired)
    );
    assert_eq!(
        store.admit_registry_link(
            b"future",
            b"owner",
            OperationBirth::Timed(401.0),
            limits,
            80.0
        ),
        Err(Error::Invalid)
    );
    assert_eq!(
        store.admit_registry_link(
            b"legacy-two",
            b"owner",
            OperationBirth::Legacy,
            limits,
            80.0
        ),
        Err(Error::Overloaded)
    );
    assert_eq!(
        store.admit_registry_link(
            b"legacy-two",
            b"other",
            OperationBirth::Legacy,
            limits,
            80.0
        ),
        Ok(())
    );
    let tighter = Limits {
        operation_bytes: 3 * 16 * 1024,
        ..limits
    };
    assert_eq!(
        store.admit_registry_link(
            b"fresh",
            b"owner",
            OperationBirth::Timed(40.0),
            tighter,
            80.0
        ),
        Err(Error::Overloaded)
    );
    store.db.execute(c"COMMIT", &[]).unwrap();
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(
        store.admit_registry_link(b"", b"owner", OperationBirth::Invalid, limits, 1000.0),
        Err(Error::Invalid)
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(
        store.admit_registry_link(
            b"fresh",
            b"owner",
            OperationBirth::Timed(40.0),
            limits,
            80.0
        ),
        Ok(())
    );
    store.db.execute(c"COMMIT", &[]).unwrap();
}

#[test]
fn projection_reconciliation_binds_literal_ids_and_honors_sqlite_variable_limits() {
    let mut db = TestDb::open();
    // SAFETY: the exclusive owner keeps the connection open. Category 9 is the variable limit.
    unsafe { sqlite3_limit(db.0, 9, 3) };
    let mut store = db.storage();
    store
        .db
        .execute(
            c"CREATE TABLE message (id TEXT PRIMARY KEY, conversationID TEXT, threadID TEXT)",
            &[],
        )
        .unwrap();
    store
        .db
        .execute(
            c"INSERT INTO message VALUES ('local/pending', 'room', 'thread'),
        ('q''?)', 'room', 'thread'), ('old', 'room', 'thread'), ('foreign', 'room', 'another')",
            &[],
        )
        .unwrap();
    let kept: [&[u8]; 1] = [b"q'?)"];
    assert_eq!(
        store.reconcile_thread(b"room", b"thread", kept.into_iter().map(Ok)),
        Err(Error::Sqlite(sqlite::MISUSE))
    );
    store.db.execute(c"BEGIN", &[]).unwrap();
    let excessive: [&[u8]; 2] = [b"a", b"b"];
    assert!(matches!(
        store.reconcile_thread(b"room", b"thread", excessive.into_iter().map(Ok)),
        Err(Error::Sqlite(_))
    ));
    let count = |store: &Storage<'_>| {
        store
            .db
            .statement(c"SELECT COUNT(*) FROM message", &[])
            .unwrap()
            .step()
            .unwrap()
            .unwrap()
            .int(0)
    };
    assert_eq!(count(&store), 4);
    store
        .reconcile_thread(b"room", b"thread", kept.into_iter().map(Ok))
        .unwrap();
    assert_eq!(count(&store), 3);
    store
        .reconcile_thread(b"room", b"thread", core::iter::empty())
        .unwrap();
    assert_eq!(count(&store), 2);
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert_eq!(count(&store), 4);
}

#[test]
fn projection_history_epoch_refuses_missing_negative_and_exhausted_state() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    store
        .db
        .execute(
            c"CREATE TABLE replicaHistory (id INTEGER PRIMARY KEY, epoch INTEGER NOT NULL)",
            &[],
        )
        .unwrap();
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(
        store.invalidate_replica_history(),
        Err(Error::HistoryUnavailable)
    );
    store
        .db
        .execute(c"INSERT INTO replicaHistory VALUES (1, -1)", &[])
        .unwrap();
    assert_eq!(
        store.invalidate_replica_history(),
        Err(Error::HistoryUnavailable)
    );
    store
        .db
        .execute(
            c"UPDATE replicaHistory SET epoch = 9223372036854775806",
            &[],
        )
        .unwrap();
    assert_eq!(store.invalidate_replica_history(), Ok(()));
    assert_eq!(
        store.invalidate_replica_history(),
        Err(Error::HistoryExhausted)
    );
    assert_eq!(
        store
            .db
            .statement(c"SELECT epoch FROM replicaHistory", &[])
            .unwrap()
            .step()
            .unwrap()
            .unwrap()
            .int(0),
        i64::MAX
    );
    store.db.execute(c"COMMIT", &[]).unwrap();
}

#[test]
fn registry_rolls_back_intent_and_identity_fence_with_the_host_transaction() {
    let mut db = TestDb::registry();
    let mut store = db.storage();
    let account = RegistryAccount {
        id: b"first",
        principal: b"owner",
        identity: b"self",
    };
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .save_registry_account(&account, b"available", false, |_, _| false)
        .unwrap();
    store.db.execute(c"COMMIT", &[]).unwrap();
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .save_registry_account(&account, b"removing", true, |_, _| false)
        .unwrap();
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert_eq!(store.registry_removal_revision(), Ok(0));
    store
        .registry_account(b"first", |record| {
            assert_eq!(record, b"available");
            Ok(())
        })
        .unwrap();

    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .db
        .execute(
            c"UPDATE registryLifecycle SET removalRevision = 9223372036854775807",
            &[],
        )
        .unwrap();
    assert_eq!(
        store.save_registry_account(&account, b"removing", true, |_, _| false),
        Err(Error::Overloaded)
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert_eq!(store.registry_removal_revision(), Ok(0));
    store
        .registry_account(b"first", |record| {
            assert_eq!(record, b"available");
            Ok(())
        })
        .unwrap();
}

#[test]
fn admission_checks_a_new_timed_operation_against_the_latest_clock() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    let reservation = Reservation {
        birth: OperationBirth::Timed(40.5),
        ..intent(b"timed", b"input")
    };
    let mut now = 99.0;
    let result = store.reserve(
        reservation,
        LIMITS,
        || {
            now += 1.0;
            now
        },
        |_| Ok(()),
    );
    assert_eq!(result, Err(Error::Expired));
    assert_eq!(now, 101.0);
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    check_value(&mut store, b"timed", None);
}

#[test]
fn a_result_over_budget_persists_uncertainty_for_retry() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .reserve(intent(b"one", b"input"), LIMITS, || 100.0, |_| Ok(()))
        .unwrap();
    let completed = store
        .finish(b"one", &[0; 64], b"unknown", LIMITS.operation_bytes)
        .unwrap();
    assert_eq!(completed, Completion::Uncertain);
    store.db.execute(c"COMMIT", &[]).unwrap();
    check_value(&mut store, b"one", Some(b"unknown"));
}

#[test]
fn recovery_visits_all_rows_and_keeps_unstarted_work() {
    struct Codec;
    impl RecoveryCodec for Codec {
        fn recover(&mut self, stored: &[u8]) -> Result<Option<Recovery<'_>>, Error> {
            match stored {
                b"accepted" => Ok(None),
                b"dispatching-one" => Ok(Some(Recovery {
                    id: b"one",
                    unknown: b"unknown",
                })),
                b"dispatching-three" => Ok(Some(Recovery {
                    id: b"three",
                    unknown: b"unknown",
                })),
                _ => Err(Error::Codec),
            }
        }
    }
    let mut db = TestDb::open();
    let mut store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    for id in [&b"one"[..], b"two", b"three"] {
        let limits = Limits {
            operation_bytes: 100,
            ..LIMITS
        };
        store
            .reserve(intent(id, b"input"), limits, || 100.0, |_| Ok(()))
            .unwrap();
    }
    store
        .finish(b"one", b"dispatching-one", b"unknown", 100)
        .unwrap();
    store
        .finish(b"three", b"dispatching-three", b"unknown", 100)
        .unwrap();
    store.recover_operations(&mut Codec).unwrap();
    store.db.execute(c"COMMIT", &[]).unwrap();
    check_value(&mut store, b"one", Some(b"unknown"));
    check_value(&mut store, b"two", Some(b"accepted"));
    check_value(&mut store, b"three", Some(b"unknown"));
}

#[test]
fn journal_sequence_and_rows_roll_back_with_the_callers_transaction() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .append_journal(b"first", true, 10, LIMITS.maximum_age, 100.0)
        .unwrap();
    store.db.execute(c"ROLLBACK", &[]).unwrap();

    store.db.execute(c"BEGIN", &[]).unwrap();
    store
        .append_journal(b"replacement", false, 10, LIMITS.maximum_age, 110.0)
        .unwrap();
    store.db.execute(c"COMMIT", &[]).unwrap();
    let mut query = store
        .db
        .statement(
            c"SELECT sequence, live, recordedAt, event FROM serviceJournal",
            &[],
        )
        .unwrap();
    let mut row = query.step().unwrap().unwrap();
    assert_eq!(row.int(0), 1);
    assert_eq!(row.int(1), 0);
    assert_eq!(row.real(2), 110.0);
    assert_eq!(row.blob(3).unwrap(), Some(&b"replacement"[..]));
}

#[test]
fn journal_sql_replay_applies_a_byte_budget_and_makes_first_row_progress() {
    let mut db = TestDb::open();
    let store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(
        store.read_journal(Some(0), 3, 256, |_, _| Ok(())),
        Ok(JournalPage::Replace)
    );
    store.db.execute(c"INSERT INTO serviceJournal VALUES
        (1, zeroblob(2097153), 1, 1000), (2, zeroblob(1048576), 1, 1001), (3, zeroblob(1048576), 1, 1002)", &[]).unwrap();
    let mut first_count = 0;
    assert_eq!(
        store.read_journal(Some(0), 3, 256, |sequence, bytes| {
            assert_eq!(sequence, 1);
            assert_eq!(bytes.len(), 2097153);
            first_count += 1;
            Ok(())
        }),
        Ok(JournalPage::Replay {
            delivered: 1,
            has_more: true
        })
    );
    assert_eq!(first_count, 1);
    let mut rows = 0;
    assert_eq!(
        store.read_journal(Some(1), 3, 256, |sequence, bytes| {
            rows += 1;
            assert_eq!(sequence, rows + 1);
            assert_eq!(bytes.len(), 1048576);
            Ok(())
        }),
        Ok(JournalPage::Replay {
            delivered: 3,
            has_more: false
        })
    );
    assert_eq!(rows, 2);
    assert_eq!(
        store.read_journal(Some(1), 3, 256, |_, _| Err(Error::Codec)),
        Err(Error::Codec)
    );
}

#[test]
fn authoritative_message_projection_retires_an_echo_and_keeps_a_verified_tombstone() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    for sql in [
        c"CREATE TABLE conversationActionState (id TEXT PRIMARY KEY, historyClearedBefore REAL)",
        c"INSERT INTO conversationActionState VALUES ('room', 1)",
        c"CREATE TABLE conversation (id TEXT PRIMARY KEY, lastActivity REAL, unreadCount INTEGER,
              lastReadAt REAL, hasUnread INTEGER, markedUnreadAt REAL, latestMainMessageAt REAL)",
        c"INSERT INTO conversation VALUES ('room', NULL, 0, NULL, 0, NULL, NULL)",
        c"CREATE TABLE syncState (id INTEGER PRIMARY KEY, localMemberID TEXT)",
        c"INSERT INTO syncState VALUES (1, 'self')",
        c"CREATE TABLE message (id TEXT PRIMARY KEY, conversationID TEXT, threadID TEXT, sender TEXT,
              text TEXT, createdAt REAL, editedAt REAL, isDeleted INTEGER, reactions TEXT, attachments TEXT,
              localID TEXT, mentions TEXT, links TEXT, cards TEXT, isReply INTEGER, callStatus TEXT,
              callMetadata TEXT, content TEXT, activity TEXT, replicaHistoryEpoch INTEGER DEFAULT 0)",
        c"CREATE TABLE messageDelivery (messageID TEXT PRIMARY KEY)",
        c"CREATE TABLE replicaHistory (id INTEGER PRIMARY KEY, epoch INTEGER)",
        c"INSERT INTO replicaHistory VALUES (1, 2)",
        c"INSERT INTO message (id, localID) VALUES ('optimistic', 'echo')",
        c"INSERT INTO messageDelivery VALUES ('server')",
        c"BEGIN",
    ] {
        store.db.execute(sql, &[]).unwrap();
    }
    let identity = MessageIdentity {
        id: b"server",
        conversation: b"room",
        local_id: Some(b"echo"),
        created_at: 1.0,
    };
    assert_eq!(store.prepare_message(&identity), Ok(false));
    let identity = MessageIdentity {
        created_at: 1.000001,
        ..identity
    };
    assert_eq!(store.prepare_message(&identity), Ok(true));
    let message = MessageRow {
        identity,
        thread: b"thread",
        sender: b"peer",
        text: b"canonical",
        reactions: b"[]",
        attachments: b"[]",
        mentions: b"[]",
        links: b"[]",
        cards: b"[]",
        call_status: Some(b"future"),
        call_metadata: Some(b"{}"),
        content: Some(b"{}"),
        activity: Some(b"future"),
        edited_at: Some(2.000001),
        deleted: false,
        reply: false,
    };
    store.persist_message(&message).unwrap();
    store.advance_message_activity(&message.identity).unwrap();
    store
        .mark_unread(b"room", b"alternative-self", 2.0, |_, _| true)
        .unwrap();
    let is_unread = |store: &Storage<'_>| {
        store
            .db
            .statement(c"SELECT hasUnread FROM conversation WHERE id = 'room'", &[])
            .unwrap()
            .step()
            .unwrap()
            .unwrap()
            .int(0)
    };
    assert_eq!(is_unread(&store), 0);
    store
        .mark_unread(b"room", b"peer", 2.0, |_, _| false)
        .unwrap();
    store.set_read_state(b"room", 1.999999, 0).unwrap();
    assert_eq!(is_unread(&store), 1);
    store.set_read_state(b"room", 2.000001, 0).unwrap();
    assert_eq!(is_unread(&store), 0);
    store.set_reactions(b"server", b"[1]").unwrap();
    store.tombstone_message(b"server").unwrap();
    let mut rows = store
        .db
        .statement(
            c"SELECT isDeleted, replicaHistoryEpoch, editedAt, reactions,
        callStatus, callMetadata, content, activity FROM message",
            &[],
        )
        .unwrap();
    let mut row = rows.step().unwrap().unwrap();
    assert_eq!(row.int(0), 1);
    assert_eq!(row.int(1), 2);
    assert_eq!(row.real(2), 2.000001);
    assert_eq!(row.text(3).unwrap(), Some(&b"[]"[..]));
    for column in 4..8 {
        assert_eq!(row.text(column).unwrap(), None);
    }
    assert!(rows.step().unwrap().is_none());
    assert!(
        store
            .db
            .statement(c"SELECT messageID FROM messageDelivery", &[])
            .unwrap()
            .step()
            .unwrap()
            .is_none()
    );
    drop(rows);
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    assert!(
        store
            .db
            .statement(c"SELECT id FROM message WHERE id = 'optimistic'", &[])
            .unwrap()
            .step()
            .unwrap()
            .is_some()
    );
}

#[test]
fn provider_checkpoint_distinguishes_replay_conflict_and_a_missing_prefix() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    let batch = ProviderBatch {
        id: b"first",
        previous: None,
        checkpoint: Some(&[]),
    };
    assert_eq!(
        store.commit_provider_checkpoint(&batch),
        Err(Error::Sqlite(sqlite::MISUSE))
    );
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(store.check_provider_batch(&batch, |_, _| false), Ok(true));
    store.commit_provider_checkpoint(&batch).unwrap();
    assert_eq!(store.check_provider_batch(&batch, |_, _| false), Ok(false));
    let conflicting = ProviderBatch {
        checkpoint: None,
        ..batch
    };
    assert_eq!(
        store.check_provider_batch(&conflicting, |_, _| false),
        Err(Error::Conflict)
    );
    let skipped = ProviderBatch {
        id: b"second",
        ..batch
    };
    assert_eq!(
        store.check_provider_batch(&skipped, |_, _| false),
        Err(Error::ResynchronizationRequired)
    );
    assert_eq!(store.check_provider_batch(&skipped, |_, _| true), Ok(false));
    store
        .provider_checkpoint(|checkpoint| {
            assert!(checkpoint.is_empty());
            Ok(())
        })
        .unwrap();
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    store
        .provider_checkpoint(|_| panic!("rolled back checkpoint"))
        .unwrap();
}

#[test]
fn an_edit_or_tombstone_cannot_be_overwritten_by_a_stale_recovery_body() {
    let original = MessageVersion {
        edited_at: 0.0,
        has_edit: false,
        deleted: false,
    };
    let edited = MessageVersion {
        edited_at: 10.0,
        has_edit: true,
        ..original
    };
    let newer = MessageVersion {
        edited_at: 10.000001,
        ..edited
    };
    let tombstone = MessageVersion {
        deleted: true,
        ..original
    };
    assert!(accepts_message_version(original, edited));
    assert!(accepts_message_version(edited, newer));
    assert!(accepts_message_version(edited, edited));
    assert!(!accepts_message_version(newer, edited));
    assert!(!accepts_message_version(edited, original));
    assert!(accepts_message_version(newer, tombstone));
    assert!(!accepts_message_version(tombstone, newer));
}

#[test]
fn notification_outbox_pages_and_acks_a_device_within_the_retention_floor() {
    let mut db = TestDb::open();
    let mut store = db.storage();
    for sql in [
        c"CREATE TABLE serviceNotificationState (id INTEGER PRIMARY KEY, sequence INTEGER, floor INTEGER, count INTEGER, bytes INTEGER)",
        c"INSERT INTO serviceNotificationState VALUES (1, 0, 0, 0, 0)",
        c"CREATE TABLE serviceNotification (sequence INTEGER PRIMARY KEY, conversation TEXT, message TEXT, position REAL)",
        c"CREATE TABLE serviceNotificationDevice (id TEXT PRIMARY KEY, acknowledged INTEGER NOT NULL)",
        c"CREATE TRIGGER added AFTER INSERT ON serviceNotification BEGIN
              UPDATE serviceNotificationState SET count = count + 1,
              bytes = bytes + length(NEW.conversation) + COALESCE(length(NEW.message), 0) + 32;
          END",
        c"CREATE TRIGGER removed AFTER DELETE ON serviceNotification BEGIN
              UPDATE serviceNotificationState SET count = count - 1,
              bytes = bytes - length(OLD.conversation) - COALESCE(length(OLD.message), 0) - 32;
          END",
        c"BEGIN",
    ] {
        store.db.execute(sql, &[]).unwrap();
    }
    assert_eq!(
        store.notifications(b"other", |_| Ok(())),
        Err(Error::NotAuthorized)
    );
    store.initialize_notifications(b"device").unwrap();
    store
        .append_notification(b"room\0legacy", None, Some(12.25))
        .unwrap();
    for _ in 0..32 {
        store
            .append_notification(b"room", Some(b"message"), None)
            .unwrap();
    }
    let mut next = 1;
    let page = store
        .notifications(b"device", |item| {
            assert_eq!(item.sequence, next);
            assert_eq!(item.conversation, b"room");
            if next == 1 {
                assert_eq!(item.message, None);
                assert_eq!(item.read_position, Some(12.25));
            } else {
                assert_eq!(item.message, Some(&b"message"[..]));
                assert_eq!(item.read_position, None);
            }
            next += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        page,
        NotificationPage {
            checkpoint: 32,
            reset: false
        }
    );
    assert_eq!(next, 33);
    assert_eq!(
        store.acknowledge_notifications(b"device", 34),
        Err(Error::Invalid)
    );
    store.acknowledge_notifications(b"device", 32).unwrap();
    store.acknowledge_notifications(b"device", 1).unwrap();
    store.initialize_notifications(b"device").unwrap();
    assert_eq!(
        store
            .notifications(b"device", |item| {
                assert_eq!(item.sequence, 33);
                Ok(())
            })
            .unwrap()
            .checkpoint,
        33
    );

    store.initialize_notifications(b"lagging").unwrap();
    for _ in 0..520 {
        store
            .append_notification(b"room", Some(b"message"), None)
            .unwrap();
    }
    assert_eq!(
        store
            .notifications(b"lagging", |_| panic!("reset must not return items"))
            .unwrap(),
        NotificationPage {
            checkpoint: 553,
            reset: true
        }
    );
    store.db.execute(c"ROLLBACK", &[]).unwrap();
    store.db.execute(c"BEGIN", &[]).unwrap();
    assert_eq!(
        store.notifications(b"device", |_| Ok(())),
        Err(Error::NotAuthorized)
    );
}

#[cfg(feature = "service-wire")]
#[test]
fn native_rust_codec_preserves_legacy_ledger_intent_and_recovers_dispatch() {
    use crate::service_wire::{Operation, OperationRecovery, Request};

    let request = Request::decode(br#"{"header":{"requestID":"retry","version":{"major":1,"minor":2},"accountRevision":"current","accountID":"fixture"},"operation":"fixtureMutation","payload":{"value":1}}"#).unwrap();
    let canonical = request.canonical_intent("fixture".into()).unwrap();
    assert_eq!(&canonical, br#"{"header":{"accountID":"fixture","requestID":"","version":{"major":1,"minor":0}},"operation":"fixtureMutation","payload":{"value":1}}"#);

    let mut db = TestDb::open();
    let mut store = db.storage();
    store.db.execute(c"BEGIN", &[]).unwrap();
    let operation = Operation {
        id: "fixture-op".into(),
        state: "dispatching".into(),
        result: None,
        failure: None,
    };
    let reservation = Reservation {
        id: b"fixture-op",
        intent: &canonical,
        accepted: br#"{"id":"fixture-op","state":"accepted"}"#,
        birth: OperationBirth::Legacy,
    };
    store
        .reserve(
            reservation,
            Limits {
                operation_bytes: 1024,
                ..LIMITS
            },
            || 100.0,
            |_| Ok(()),
        )
        .unwrap();
    store
        .finish(b"fixture-op", &operation.encode().unwrap(), b"", 1024)
        .unwrap();
    store
        .recover_operations(&mut OperationRecovery::default())
        .unwrap();
    store.db.execute(c"COMMIT", &[]).unwrap();
    check_value(
        &mut store,
        b"fixture-op",
        Some(br#"{"id":"fixture-op","state":"unknown"}"#),
    );
}
