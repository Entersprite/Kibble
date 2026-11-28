use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::{
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::RegistryPolicy,
};

const AUTH: &str = "AUTH=registered";
const UP_TO: i64 = 1_790_000_000_112_221;
const ACKNOWLEDGED: i64 = UP_TO + 41;

#[tokio::test]
async fn read_mutations_recheck_policy_and_preserve_only_confirmed_state() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let (started, thread_held) = oneshot::channel();
    let (release, continue_read) = mpsc::channel();
    let (group_started, group_held) = oneshot::channel();
    let (release_group, finish_group) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(
            &listener,
            true,
            &[world_item_with_mark(
                "one",
                30,
                false,
                Some((UP_TO - 20) as u64),
            )],
        );
        opened.send(()).unwrap();
        let mut topic = request(&listener, "mark_topic_readstate", true, UP_TO + 1);
        started.send(()).unwrap();
        continue_read.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(topic.get_mut(), &[18, 2, 8, 1], "");

        let mut unread = request(&listener, "set_topic_unread_timestamp", true, UP_TO - 1);
        reply(unread.get_mut(), &[10, 0], "");

        let mut clear = request(&listener, "set_mark_as_unread_timestamp", false, 0);
        reply(clear.get_mut(), &[10, 0], "");
        let mut group = request(&listener, "mark_group_readstate", false, UP_TO + 1);
        group_started.send(()).unwrap();
        finish_group.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(group.get_mut(), &group_response("one", ACKNOWLEDGED), "");

        let mut sparse = request(&listener, "mark_group_readstate", false, UP_TO + 1);
        // The read-state contains an address with an empty user ID and no position.
        reply(sparse.get_mut(), &[10, 4, 10, 2, 10, 0], "");
        let mut wrong = request(&listener, "mark_group_readstate", false, UP_TO + 1);
        reply(
            wrong.get_mut(),
            &group_response("different", ACKNOWLEDGED + 1_000),
            "",
        );

        let mut allowed = request(&listener, "set_topic_unread_timestamp", true, 0);
        reply(allowed.get_mut(), &[10, 0], "");
        let mut missing = request(&listener, "mark_topic_readstate", true, UP_TO + 1);
        reply(missing.get_mut(), &[10, 0], "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        ready.await.unwrap();
        loop {
            let summary = owner.control(|host| host.account_snapshot(
                br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#,
                TRUSTED, now(),
            )).unwrap().unwrap();
            let summary: Value = serde_json::from_slice(&summary).unwrap();
            if summary["accounts"][0]["connection"]["type"] == "connected" {
                assert_eq!(summary["accounts"][0]["capabilities"]["canMarkRead"], true);
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let stream = live(&owner);
        let first = submit(&owner, "thread-read", mark_topic());
        thread_held.await.unwrap();
        let denied = submit(&owner, "queued-clear", mark_unread(None));
        assert_eq!(operation(&owner, "queued-clear").await["state"], "accepted");
        assert_failure(receive(submit(&owner, "queued-clear", mark_unread(None))).await, "operationUnknown");
        let policy = successful(receive(update_policy(&owner, "deny", "0", false)).await);
        assert_eq!(policy["revision"], "1");
        release.send(()).unwrap();
        successful(receive(first).await);
        assert_failure(receive(denied).await, "privacyDenied");
        let terminal = operation(&owner, "queued-clear").await;
        assert_eq!(terminal["state"], "failed");
        assert_eq!(terminal["failure"]["code"], "privacyDenied");
        successful(receive(submit(&owner, "unread", mark_unread(Some(UP_TO)))).await);

        successful(receive(update_policy(&owner, "allow", "1", true)).await);
        assert_failure(receive(submit(&owner, "queued-clear", mark_unread(None))).await, "privacyDenied");
        assert_failure(receive(submit(&owner, "unknown-conversation", mark_group("space/unknown"))).await, "privacyDenied");

        install_policy_bytes(&directory, b"0", br#"{"schemaVersion":2,"records":[]}"#);
        assert_failure(receive(submit(&owner, "group", mark_group("space/one"))).await, "policyUnavailable");
        assert_eq!(operation(&owner, "group").await["state"], "accepted");
        install_policy_bytes(&directory, b"1", br#"{"schemaVersion":1,"records":[]}"#);

        let pending = submit(&owner, "group", mark_group("space/one"));
        group_held.await.unwrap();
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert!(events.iter().any(|event| event["type"] == "conversationUnreadMarkChanged" && event["at"].is_null()));
        assert!(!events.iter().any(|event| event["type"] == "readStateChanged"));
        release_group.send(()).unwrap();
        let accepted = successful(receive(pending).await);
        assert_eq!(successful(receive(submit(&owner, "group", mark_group("space/one"))).await), accepted);

        successful(receive(submit(&owner, "absent-position", mark_group("space/one"))).await);
        assert_failure(receive(submit(&owner, "wrong-address", mark_group("space/one"))).await, "operationUnknown");
        successful(receive(submit(&owner, "clear-permitted", mark_unread(None))).await);
        assert_failure(receive(submit(&owner, "no-revision", mark_topic())).await, "operationUnknown");
        assert_eq!(operation(&owner, "no-revision").await["state"], "unknown");

        collect(&stream, &mut events);
        let group_changes: Vec<_> = events.iter().filter(|event| event["type"] == "readStateChanged").cloned().collect();
        assert_eq!(group_changes, [json!({"type":"readStateChanged","conversationID":"space/one","lastReadAt":date(ACKNOWLEDGED),"unread":3})]);
        let topic_changes: Vec<_> = events.iter().filter(|event| event["type"] == "threadChanged").map(|event| event["change"].clone()).collect();
        assert_eq!(topic_changes, [json!({"type":"read","upTo":date(UP_TO+1)}), json!({"type":"markedUnread","at":date(UP_TO-1)}), json!({"type":"markedUnread"})]);
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn submit(owner: &EmbeddedHost, id: &str, command: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "sendCommand",
        json!({"operationID":id,"command":command}),
        context("session"),
    )
}

async fn operation(owner: &EmbeddedHost, id: &str) -> Value {
    successful(
        receive(submit_control(
            owner,
            "lookup",
            "getOperation",
            json!({"operationID":id}),
            context("session"),
        ))
        .await,
    )
}

fn mark_topic() -> Value {
    json!({"type":"markThreadRead","conversationID":"space/one","threadID":"topic","upTo":date(UP_TO)})
}

fn mark_group(conversation: &str) -> Value {
    json!({"type":"markRead","conversationID":conversation,"upTo":date(UP_TO)})
}

fn mark_unread(mark: Option<i64>) -> Value {
    let mut value =
        json!({"type":"setThreadUnreadMark","conversationID":"space/one","threadID":"topic"});
    if let Some(mark) = mark {
        value["at"] = json!(date(mark));
    }
    value
}

fn update_policy(owner: &EmbeddedHost, id: &str, expected: &str, enabled: bool) -> PendingRequest {
    let value = json!({"expectedRevision":expected,"settings":{"schemaVersion":1,"records":[{
        "scope":{"type":"global"},"value":{"type":"rule","rule":{"readReceipts":enabled}},
        "modifiedAt":"2026-01-01T00:00:00.000Z","modifiedBy":"device"
    }]}});
    submit_control(owner, id, "setAccountPolicy", value, context("session"))
}

fn install_policy_bytes(directory: &Directory, expected: &[u8], settings: &[u8]) {
    let mut registry = database(&directory.0.join("registry.sqlite"));
    registry
        .write(|storage| {
            storage.write_registry_policy(
                &RegistryPolicy::Default {
                    principal: b"owner",
                },
                expected,
                settings,
                |_| Ok(()),
            )
        })
        .unwrap();
}

fn request(
    listener: &TcpListener,
    method: &str,
    topic_scoped: bool,
    time: i64,
) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, method, AUTH);
    let group = group_id("one");
    let mut address = Vec::new();
    if topic_scoped {
        part(&mut address, 2, b"topic");
        part(&mut address, 3, &group);
    } else {
        address = group;
    }
    let mut expected = Vec::new();
    part(&mut expected, 1, &address);
    number(&mut expected, 2, time as u64);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

fn group_response(space: &str, position: i64) -> Vec<u8> {
    let mut user = Vec::new();
    part(&mut user, 1, b"self");
    let mut address = Vec::new();
    part(&mut address, 1, &user);
    part(&mut address, 2, &group_id(space));
    let mut state = Vec::new();
    part(&mut state, 1, &address);
    number(&mut state, 2, position as u64);
    number(&mut state, 4, 3);
    let mut response = Vec::new();
    part(&mut response, 1, &state);
    response
}

fn group_id(space: &str) -> Vec<u8> {
    let mut value = Vec::new();
    part(&mut value, 1, space.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &value);
    group
}
