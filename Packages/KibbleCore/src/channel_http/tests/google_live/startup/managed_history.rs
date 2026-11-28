use super::{
    managed_activity::{attach, forward, watch_group},
    managed_commands::{assert_failure, context, receive, successful},
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const START: u64 = 1_790_000_000_123_000;
const HEAD: u64 = 1_790_000_000_112_222;
const BOOT: &[u8] = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"boot"},"operation":"watchAccounts","payload":{}}"#;

#[tokio::test]
async fn attached_replacement_snapshots_restore_only_the_selected_history_and_repair_gaps() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let clock: DateTime<Utc> = std::time::SystemTime::now().into();
    let head = (clock.timestamp_micros() - 10_000_000) as u64;
    let (started, initial) = oneshot::channel();
    let (send_history, release_history) = mpsc::channel();
    let (repair_started, repair_waiting) = oneshot::channel();
    let (send_repair, release_repair) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut world = world_item("one", 30, false);
        number(&mut world, 3, head);
        let mut read = Vec::new();
        number(&mut read, 2, head);
        number(&mut read, 29, head);
        part(&mut world, 4, &read);
        let mut poll = boot(&listener, true, &[world, world_item("two", 31, false)]);
        let mut plain = topics_rpc(&listener, None);
        started.send(()).unwrap();
        release_history
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let original = topic_page(
            "one",
            "original",
            &[message("one", "original", "original", head)],
        );
        reply(plain.get_mut(), &topics_response(&[original]), "");

        let mut interest = forward(
            &listener,
            "synthetic",
            "AUTH=registered",
            "0",
            "2",
            "[null,null,null,null,null,null,null,[[[[\"one\"]]]]]",
        );
        reply(interest.get_mut(), &[], "");
        let mut repairing = topics_rpc(&listener, None);
        repair_started.send(()).unwrap();
        release_repair.recv_timeout(Duration::from_secs(5)).unwrap();
        let repaired = topic_page(
            "one",
            "newer",
            &[message("one", "newer", "newer", head + 1)],
        );
        reply(repairing.get_mut(), &topics_response(&[repaired]), "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_refill(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(14), async {
        wait_ready(&owner).await;
        let baseline = live(&owner);
        initial.await.unwrap();
        let joined = transcript(&owner, "joining-repair", None);
        owner.control(|_| ()).unwrap();
        send_history.send(()).unwrap();
        let joined = successful(receive(joined).await);
        assert_eq!(joined["messages"][0]["id"], "original");
        let mut events = Vec::new();
        loop {
            collect(&baseline, &mut events);
            if events.iter().any(|event| event["backfill"]["running"] == false) { break; }
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(events.iter().filter(|event| event["type"] == "historyLoaded").count(), 1);

        owner.control(|host| {
            host.commit_loopback_events("cache", "cached-pins", &[
                br#"{"type":"messagePinsLoaded","conversationID":"space/one","pins":{"messages":[],"members":[],"canModify":true}}"#,
                br#"{"type":"messagePinsLoaded","conversationID":"space/two","pins":{"messages":[],"members":[],"canModify":true}}"#,
            ], std::time::SystemTime::now().into())
        }).unwrap().unwrap();
        let one = attach(&owner, "chosen", "1").await;
        let two = attach(&owner, "other", "1").await;
        successful(watch_group(&owner, "chosen", &one, "1", "space/one").await);
        let pull = successful(receive(submit_control(&owner, "pull", "readEvents",
            json!({"limit":256}), context("chosen"))).await);
        assert_histories(&pull["snapshot"], "original");
        let chosen = replacement(&owner, "chosen", &one).unwrap();
        let other = replacement(&owner, "other", &two).unwrap();
        let unscoped = snapshot(&other.initial_page);
        assert!(!unscoped.as_array().unwrap().iter().any(|event|
            matches!(event["type"].as_str(), Some("historyLoaded" | "messagePinsLoaded"))));
        assert!(matches!(replacement(&owner, "other", &one),
            Err(crate::service_wire::host::EndpointError::AttachmentExpired)));
        assert_histories(&snapshot(&chosen.initial_page), "original");
        let mut warmed = Vec::new();
        loop {
            collect(&chosen, &mut warmed);
            if warmed.iter().any(|event| event["history"]["messages"][0]["id"] == "original") { break; }
            time::sleep(Duration::from_millis(5)).await;
        }
        owner.control(|host| {
            host.commit_loopback_events("cache", "scoped-loss", &[
                br#"{"type":"historyInvalidated","conversationIDs":["space/one"]}"#,
            ],std::time::SystemTime::now().into())
        }).unwrap().unwrap();
        repair_waiting.await.unwrap();
        let missing = replacement(&owner, "chosen", &one).unwrap();
        let missing = snapshot(&missing.initial_page);
        assert_eq!(missing.as_array().unwrap().iter().find(|event|
            event["type"] == "historyLoaded").unwrap()["history"]["messages"], json!([]));
        send_repair.send(()).unwrap();
        loop {
            let page = match chosen.try_next() {
                crate::service_wire::host::LiveEventPoll::Frame(frame) =>
                    Some(EventPage::decode(&frame).unwrap()),
                _ => None,
            };
            if let Some(page) = page {
                if page.events.iter().any(|event| {
                    let value: Value = serde_json::from_str(event.event.get()).unwrap();
                    value["history"]["messages"][0]["id"] == "newer" && !event.is_live_arrival
                }) { break; }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let retired = attach(&owner, "chosen", "2").await;
        assert_ne!(retired, one);
        let fresh = replacement(&owner, "chosen", &retired).unwrap();
        assert!(!snapshot(&fresh.initial_page).as_array().unwrap().iter().any(|event|
            event["type"] == "historyLoaded"));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn replacement(
    owner: &EmbeddedHost,
    session: &str,
    attachment: &str,
) -> Result<crate::service_wire::host::LiveEventStream, crate::service_wire::host::EndpointError> {
    let context = context(session);
    let bytes = serde_json::to_vec(&json!({
        "header":{"version":{"major":1,"minor":0},"requestID":"replacement",
            "accountID":"cache","accountRevision":"initial:cache"},
        "operation":"readEvents","payload":{"limit":256,"clientAttachmentID":attachment,
            "cursor":{"accountID":"cache","streamID":"obsolete","sequence":"0"}},
    }))
    .unwrap();
    owner
        .control(move |host| context.with(|context| host.open_live_events(&bytes, context, now())))
        .unwrap()
}

fn snapshot(bytes: &[u8]) -> Value {
    let page = EventPage::decode(bytes).unwrap();
    serde_json::from_str(page.snapshot.unwrap().get()).unwrap()
}

fn assert_histories(snapshot: &Value, expected: &str) {
    let events = snapshot.as_array().unwrap();
    let pins: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "messagePinsLoaded")
        .collect();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0]["conversationID"], "space/one");
    let histories: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "historyLoaded")
        .collect();
    assert_eq!(histories.len(), 1);
    assert_eq!(histories[0]["history"]["conversationID"], "space/one");
    assert_eq!(histories[0]["history"]["messages"][0]["id"], expected);
    assert_ne!(histories[0]["history"]["isComplete"], true);
}

#[tokio::test]
async fn thread_history_reloads_after_a_live_arrival_and_commits_the_addressed_page() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (held, first_attempt) = oneshot::channel();
    let (release, close_attempt) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut page = requests(&listener, Some(false));
        let arrival = frame(&json!([[
            2,
            live_message("one", "live-reply", 31, "Live reply")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", arrival.len()).unwrap();
        poll.get_mut().write_all(&arrival).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        held.send(()).unwrap();
        close_attempt.recv_timeout(Duration::from_secs(5)).unwrap();
        let first = listing(&[message("one", "thread", "thread", START)]);
        reply(page.get_mut(), &first, "");

        let mut page = requests(&listener, Some(false));
        let answer = listing(&[
            message("one", "thread", "live-reply", START + 456),
            message("one", "thread", "thread", START),
        ]);
        reply(page.get_mut(), &answer, "");

        let mut page = requests(&listener, None);
        let wrong = listing(&[message("one", "elsewhere", "elsewhere", START)]);
        reply(page.get_mut(), &wrong, "");

        let mut page = requests(&listener, None);
        reply(page.get_mut(), &[], "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(14), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        let mut untrusted = context("session");
        untrusted.grants.clear();
        assert_failure(
            receive(submit_control(
                &owner,
                "no-grant",
                "loadThread",
                json!({"conversationID":"space/one","threadID":"thread"}),
                untrusted,
            ))
            .await,
            "notAuthorized",
        );
        let pending = load(&owner, "history", "space/one");
        first_attempt.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .any(|event| event["message"]["id"] == "live-reply")
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!events.iter().any(|event| event["type"] == "historyLoaded"));
        release.send(()).unwrap();
        let page = successful(receive(pending).await);
        assert_eq!(page["isComplete"], true);
        assert_eq!(page["messages"][0]["id"], "thread");
        assert_eq!(page["messages"][1]["id"], "live-reply");
        assert_eq!(page["checkpoint"]["accountID"], "cache");
        assert!(page["checkpoint"]["sequence"].as_str().is_some());
        assert_failure(
            receive(load(&owner, "wrong", "space/one")).await,
            "providerFailure",
        );
        assert_failure(
            receive(load(&owner, "missing", "space/missing")).await,
            "invalidRequest",
        );
        let empty = successful(receive(load(&owner, "empty", "space/one")).await);
        assert_eq!(empty["isComplete"], false);
        assert_eq!(empty["messages"], json!([]));
        collect(&stream, &mut events);
        let pages: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "historyLoaded")
            .collect();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["history"]["messages"], page["messages"]);
        assert_eq!(pages[1]["history"]["isComplete"], false);
        let follows: Vec<_> = events
            .iter()
            .filter(|event| event["change"]["type"] == "followed")
            .collect();
        assert_eq!(follows.len(), 1);
        assert_eq!(follows[0]["change"]["followed"], true);
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn transcript_history_anchors_at_the_world_head_and_pages_strictly_before_the_cursor() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (plain_started, first_page) = oneshot::channel();
    let (send_plain, release_plain) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let cached_time = HEAD - 500;
        let cached_root = message("one", "recent", "recent", cached_time);
        let recent = topic_page(
            "one",
            "recent",
            &[
                message("one", "recent", "reply", HEAD - 200),
                cached_root.clone(),
            ],
        );
        let mut plain = topics_rpc(&listener, None);
        plain_started.send(()).unwrap();
        release_plain.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut first = topics_response(&[recent.clone()]);
        part(&mut first, 6, &[8, 1]);
        reply(plain.get_mut(), &first, "");

        let mut newest = topics_rpc(&listener, Some(HEAD));
        let latest = topic_page("one", "head", &[message("one", "head", "head", HEAD)]);
        reply(newest.get_mut(), &topics_response(&[recent, latest]), "");

        let mut previous = topics_rpc(&listener, Some(cached_time));
        let earlier = topic_page(
            "one",
            "early",
            &[message("one", "early", "early", cached_time - 1)],
        );
        let around = topic_page(
            "one",
            "recent",
            &[
                cached_root,
                message("one", "recent", "later", cached_time + 1),
            ],
        );
        reply(previous.get_mut(), &topics_response(&[around, earlier]), "");

        let uncached_time = cached_time - 2;
        let mut root = cursor_rpc(&listener, "uncached");
        reply(
            root.get_mut(),
            &listing(&[message("one", "uncached", "uncached", uncached_time)]),
            "",
        );
        let mut before_uncached = topics_rpc(&listener, Some(uncached_time));
        let earlier = topic_page(
            "one",
            "old",
            &[message("one", "old", "old", uncached_time - 1)],
        );
        reply(before_uncached.get_mut(), &topics_response(&[earlier]), "");

        let mut wrong = cursor_rpc(&listener, "unknown");
        reply(
            wrong.get_mut(),
            &listing(&[message("another", "unknown", "unknown", uncached_time)]),
            "",
        );

        let mut foreign = topics_rpc(&listener, Some(uncached_time - 1));
        let other_conversation = topic_page(
            "another",
            "wrong",
            &[message("another", "wrong", "wrong", uncached_time - 4)],
        );
        reply(
            foreign.get_mut(),
            &topics_response(&[other_conversation]),
            "",
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(14), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        let original = transcript(&owner, "original", None);
        first_page.await.unwrap();
        let replacement = transcript(&owner, "latest", None);
        owner.control(|_| ()).unwrap();
        drop(original);
        send_plain.send(()).unwrap();
        let first = successful(receive(replacement).await);
        assert_eq!(page_ids(&first), ["recent", "reply", "head"]);
        assert_eq!(first["isComplete"], false);
        let previous = successful(receive(transcript(&owner, "older", Some("recent"))).await);
        assert_eq!(page_ids(&previous), ["early"]);
        let uncached =
            successful(receive(transcript(&owner, "cached-root", Some("uncached"))).await);
        assert_eq!(page_ids(&uncached), ["old"]);
        assert_failure(
            receive(transcript(&owner, "wrong-root", Some("unknown"))).await,
            "providerFailure",
        );
        assert_failure(
            receive(transcript(&owner, "foreign-page", Some("old"))).await,
            "providerFailure",
        );

        let mut events = Vec::new();
        collect(&stream, &mut events);
        let history: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "historyLoaded")
            .collect();
        assert_eq!(history.len(), 3);
        for (event, page) in history.into_iter().zip([first, previous, uncached]) {
            assert_eq!(event["history"]["conversationID"], "space/one");
            assert!(event["history"]["threadID"].is_null());
            assert_eq!(event["history"]["messages"], page["messages"]);
            assert!(page["checkpoint"]["sequence"].as_str().is_some());
        }
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "readReceiptsChanged"
                    && event["activity"]["conversationID"] == "space/one"
                    && event["activity"]["enabled"] == true)
        );
        let counts: Vec<_> = events
            .iter()
            .filter(|event| event["change"]["type"] == "counted")
            .collect();
        assert_eq!(counts.len(), 1);
        assert_eq!(counts[0]["threadID"], "recent");
        assert_eq!(counts[0]["change"]["messages"], 2);
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) async fn wait_ready(owner: &EmbeddedHost) {
    loop {
        let summary = owner
            .control(|host| host.account_snapshot(BOOT, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_slice(&summary).unwrap();
        if value["accounts"][0]["connection"]["type"] == "connected" {
            break;
        }
        time::sleep(Duration::from_millis(5)).await;
    }
}

fn transcript(owner: &EmbeddedHost, id: &str, cursor: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        id,
        "loadMessages",
        json!({"conversationID":"space/one","cursor":cursor}),
        context("session"),
    )
}

fn page_ids(page: &Value) -> Vec<&str> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["id"].as_str().unwrap())
        .collect()
}

fn topics_rpc(listener: &TcpListener, anchor: Option<u64>) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "list_topics", "AUTH=registered");
    let mut expected = Vec::new();
    number(&mut expected, 2, 50);
    number(&mut expected, 3, 50);
    if let Some(anchor) = anchor {
        let mut time = Vec::new();
        number(&mut time, 1, anchor);
        let mut filter = Vec::new();
        part(&mut filter, 5, &time);
        part(&mut expected, 4, &filter);
    }
    part(&mut expected, 8, &[10, 5, 10, 3, b'o', b'n', b'e']);
    if anchor.is_some() {
        number(&mut expected, 11, 2);
    }
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

fn cursor_rpc(listener: &TcpListener, cursor: &str) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "list_messages", "AUTH=registered");
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic("one", cursor));
    let mut expected = Vec::new();
    part(&mut expected, 1, &parent);
    number(&mut expected, 2, 1);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

fn topic_page(space: &str, id: &str, replies: &[Vec<u8>]) -> Vec<u8> {
    let mut row = Vec::new();
    part(&mut row, 1, &topic(space, id));
    for reply in replies {
        part(&mut row, 7, reply);
    }
    row
}

fn topics_response(topics: &[Vec<u8>]) -> Vec<u8> {
    let mut response = Vec::new();
    for topic in topics {
        part(&mut response, 1, topic);
    }
    response
}

fn load(owner: &EmbeddedHost, id: &str, conversation: &str) -> PendingRequest {
    submit_control(
        owner,
        id,
        "loadThread",
        json!({
            "conversationID":conversation,"threadID":"thread"
        }),
        context("session"),
    )
}

fn requests(listener: &TcpListener, muted: Option<bool>) -> BufReader<TcpStream> {
    let topic = topic("one", "thread");
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic);
    let mut expected_page = Vec::new();
    part(&mut expected_page, 1, &parent);
    number(&mut expected_page, 2, 500);
    part(
        &mut expected_page,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    let mut expected_metadata = Vec::new();
    part(&mut expected_metadata, 1, &topic);

    let mut messages = None;
    let mut metadata = false;
    for _ in 0..2 {
        let (mut socket, request) = accept(listener);
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=registered; COMPASS=new"
        );
        assert_eq!(request.header("x-framework-xsrf-token"), "test");
        let mut body = vec![0; request.header("content-length").parse().unwrap()];
        socket.read_exact(&mut body).unwrap();
        match request.target.split_once('?').unwrap().0 {
            "/u/2/api/list_messages" => {
                assert_eq!(body, expected_page);
                assert!(messages.replace(socket).is_none());
            }
            "/u/2/api/get_user_topic_metadata" => {
                assert_eq!(body, expected_metadata);
                assert!(!metadata);
                metadata = true;
                let answer = muted.map(|value| [16, u8::from(value)]);
                reply(
                    socket.get_mut(),
                    answer.as_ref().map_or(&[], |value| value.as_slice()),
                    "",
                );
            }
            path => panic!("unexpected request: {path}"),
        }
    }
    assert!(metadata);
    messages.unwrap()
}

pub(super) fn topic(space: &str, id: &str) -> Vec<u8> {
    let mut room = Vec::new();
    part(&mut room, 1, space.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &room);
    let mut topic = Vec::new();
    part(&mut topic, 2, id.as_bytes());
    part(&mut topic, 3, &group);
    topic
}

pub(super) fn message(space: &str, thread: &str, id: &str, created: u64) -> Vec<u8> {
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic(space, thread));
    let mut address = Vec::new();
    part(&mut address, 1, &parent);
    part(&mut address, 2, id.as_bytes());
    let mut body = Vec::new();
    part(&mut body, 1, &address);
    number(&mut body, 3, created);
    part(&mut body, 10, b"history row");
    body
}

fn listing(rows: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for row in rows {
        part(&mut body, 1, row);
    }
    body
}
