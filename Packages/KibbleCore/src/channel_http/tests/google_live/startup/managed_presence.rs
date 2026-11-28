use super::{
    managed_activity::{ACTIVE, attach, forward, hint},
    managed_commands::{assert_failure, successful},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, GoogleStart};

const AUTH: &str = "AUTH=registered";

#[tokio::test]
async fn native_presence_polls_known_humans_and_retires_stale_claims() {
    let directory = Directory::new();
    seed_member_directory(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (baseline_started, waiting_baseline) = oneshot::channel();
    let (finish_baseline, baseline_reply) = mpsc::channel();
    let (stale_started, waiting_stale) = oneshot::channel();
    let (finish_stale, stale_reply) = mpsc::channel();
    let current: DateTime<Utc> = std::time::SystemTime::now().into();
    // Keep the expiry in the future and its wire precision independent of the host clock.
    let expires = DateTime::from_timestamp(current.timestamp() + 300, 123_456_000).unwrap();
    let wire_expiry = expires.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        register(&listener);
        let (mut poll, _) = handshake(&listener);
        poll.get_mut().write_all(b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\nContent-Length: 1\r\nConnection: close\r\n\r\n").unwrap();
        let mut ping = forward(&listener, "synthetic", AUTH, "0", "1", ACTIVE);
        reply(ping.get_mut(), &[], "");
        respond(
            &listener,
            "paginated_world",
            AUTH,
            WORLD_REQUEST,
            &directory_page(20, &[world_item("one", 30, false)]),
        );

        let mut baseline = await_presence(&listener, &["baseline", "self"]);
        baseline_started.send(()).unwrap();
        baseline_reply.recv_timeout(Duration::from_secs(5)).unwrap();
        let baseline_status = user_status("Focus", Some(expires.timestamp_micros() as u64));
        reply(
            baseline.get_mut(),
            &presence_report(&[("baseline", 1, Some(&baseline_status))]),
            "",
        );

        let mut discard = await_presence(&listener, &["discard"]);
        stale_started.send(()).unwrap();
        stale_reply.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            discard.get_mut(),
            &presence_report(&[("discard", 1, None)]),
            "",
        );

        let mut watch = await_presence(&listener, &["watched"]);
        let watching = user_status("Travel", None);
        reply(
            watch.get_mut(),
            &presence_report(&[("watched", 77, Some(&watching))]),
            "",
        );

        let mut incomplete = await_presence(&listener, &["baseline", "self", "watched"]);
        // The baseline member was omitted. The watched member was answered
        // without user_status, so the latter keeps its custom status.
        reply(
            incomplete.get_mut(),
            &presence_report(&[("watched", 1, None)]),
            "",
        );

        let mut failing = await_presence(&listener, &["baseline", "self", "watched"]);
        failing
            .get_mut()
            .write_all(
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();

        let mut recovery = await_presence(&listener, &["baseline", "self", "watched"]);
        reply(
            recovery.get_mut(),
            &presence_report(&[("baseline", 2, None), ("watched", 4, None)]),
            "",
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_presence(
            GoogleStart {
                account: "cache".into(),
                revision: "initial:cache".into(),
                account_index: Some(2),
                user_agent: "fixture".into(),
                api_key: "fixture".into(),
                xsrf_token: Some("test".into()),
                punctual_key: None,
                batch: None,
            },
            transport,
            cookies,
            Duration::from_millis(800),
        )
        .unwrap();
    let events = time::timeout(Duration::from_secs(12), async {
        waiting_baseline.await.unwrap();
        let stream = owner
            .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let lease = attach(&owner, "session", "1").await;
        finish_baseline.send(()).unwrap();
        successful(
            hint(
                &owner,
                "session",
                &lease,
                "1",
                json!({"type":"watchPresence","members":["discard","unknown","app"]}),
            )
            .await,
        );
        waiting_stale.await.unwrap();
        assert_failure(
            hint(
                &owner,
                "session",
                &lease,
                "1",
                json!({"type":"watchPresence","members":["watched"]}),
            )
            .await,
            "operationConflict",
        );
        successful(
            hint(
                &owner,
                "session",
                &lease,
                "2",
                json!({"type":"watchPresence","members":["watched"]}),
            )
            .await,
        );
        successful(
            hint(
                &owner,
                "session",
                &lease,
                "1",
                json!({"type":"watchPresence","members":[]}),
            )
            .await,
        );
        finish_stale.send(()).unwrap();
        let mut events = Vec::new();
        loop {
            if let LiveEventPoll::Frame(frame) = stream.try_next() {
                for event in EventPage::decode(&frame).unwrap().events {
                    let event: Value = serde_json::from_str(event.event.get()).unwrap();
                    if matches!(
                        event["type"].as_str(),
                        Some("presenceChanged" | "statusChanged")
                    ) || event["syncStatus"]["resource"] == "presence"
                    {
                        let ready = event["syncStatus"]["phase"] == "ready";
                        events.push(event);
                        if ready {
                            return events;
                        }
                    }
                }
            } else {
                time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    let status = |text: &str| {
        json!({
            "text":text,"emoji":"🎵","customEmojiShortcode":"focus",
            "customEmoji":{"id":"emoji","shortcode":"focus","imageToken":"fixture-read-token"}
        })
    };
    let mut baseline_status = status("Focus");
    baseline_status["expiresAt"] = json!(wire_expiry);
    assert_eq!(
        events,
        [
            json!({"type":"presenceChanged","member":"baseline","presence":"doNotDisturb","doNotDisturbUntil":wire_expiry}),
            json!({"type":"statusChanged","member":"baseline","status":baseline_status}),
            json!({"type":"presenceChanged","member":"watched","presence":"presence=77"}),
            json!({"type":"statusChanged","member":"watched","status":status("Travel")}),
            json!({"type":"presenceChanged","member":"baseline","presence":"absent"}),
            json!({"type":"presenceChanged","member":"watched","presence":"active"}),
            json!({"type":"statusChanged","member":"baseline","status":null}),
            json!({"type":"presenceChanged","member":"watched","presence":"absent"}),
            json!({"type":"statusChanged","member":"watched","status":null}),
            json!({"type":"resourceSyncChanged","syncStatus":{"resource":"presence","phase":"failed","error":{"type":"transport","message":"Could not refresh member presence."}}}),
            json!({"type":"presenceChanged","member":"baseline","presence":"inactive"}),
            json!({"type":"presenceChanged","member":"watched","presence":"SHARING_DISABLED"}),
            json!({"type":"resourceSyncChanged","syncStatus":{"resource":"presence","phase":"ready"}}),
        ]
    );
}

fn seed_member_directory(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    let events: &[&[u8]] = &[
        br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space","members":["baseline"]}]}"#,
        br#"{"type":"membersResolved","members":[{"id":"baseline","kind":"human"},{"id":"discard","kind":"human","displayName":"Discard"},{"id":"watched","kind":"human","displayName":"Watched"},{"id":"app","kind":"app","displayName":"App"}]}"#,
    ];
    host.commit_provider(
        &provider,
        &ProviderDelivery {
            id: "presence-fixture",
            events,
            previous_checkpoint: None,
            checkpoint: None,
            is_live: false,
        },
        now(),
    )
    .unwrap();
}

pub(super) fn await_presence(listener: &TcpListener, ids: &[&str]) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "get_user_presence", AUTH);
    let mut expected = Vec::new();
    for id in ids {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        part(&mut expected, 1, &user);
    }
    number(&mut expected, 2, 1);
    number(&mut expected, 3, 1);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

pub(super) fn presence_report(rows: &[(&str, u64, Option<&[u8]>)]) -> Vec<u8> {
    let mut result = Vec::new();
    for (id, state, status) in rows {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        let mut report = Vec::new();
        part(&mut report, 1, &user);
        number(&mut report, 2, *state);
        if let Some(status) = status {
            part(&mut report, 5, status);
        }
        part(&mut result, 1, &report);
    }
    result
}

pub(super) fn user_status(text: &str, expiry: Option<u64>) -> Vec<u8> {
    let mut status = Vec::new();
    let mut custom = Vec::new();
    part(&mut custom, 1, text.as_bytes());
    if let Some(until) = expiry {
        let mut dnd = Vec::new();
        number(&mut dnd, 1, 2);
        number(&mut dnd, 2, until);
        part(&mut status, 2, &dnd);
        number(&mut custom, 3, until);
    }
    let mut emoji = Vec::new();
    part(&mut emoji, 1, "🎵".as_bytes());
    let mut image = Vec::new();
    part(&mut image, 1, b"emoji");
    part(&mut image, 3, b"focus");
    part(&mut image, 9, b"fixture-read-token");
    part(&mut emoji, 2, &image);
    part(&mut custom, 4, &emoji);
    part(&mut status, 6, &custom);
    status
}
