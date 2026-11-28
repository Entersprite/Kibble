use super::{
    managed_activity::{ACTIVE, attach, forward, heartbeat_request, hint, own_status},
    managed_commands::{assert_failure, context, receive, successful},
    managed_presence::{await_presence, presence_report, user_status},
    *,
};
use crate::service_wire::host::{
    LiveEventStream,
    runtime::{EmbeddedHost, GoogleStart, PendingRequest},
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];

#[tokio::test]
async fn own_status_writes_confirm_by_part_and_resume_device_activity() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (first_read, presence_held) = oneshot::channel();
    let (resume, active) = oneshot::channel();
    let (applied, wait_status) = mpsc::channel();
    let (projected, wait_presence) = oneshot::channel();
    let expiry = (realtime() + chrono::TimeDelta::minutes(7)).timestamp_micros();
    let requested_end = (realtime() + chrono::TimeDelta::minutes(9)).timestamp_micros();
    let server_end = requested_end + 25_000_000;
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let mut held_presence = await_presence(&listener, &["self"]);
        first_read.send(()).unwrap();

        let (mut custom, request) = next_rpc_with_body(&listener, "set_custom_status", AUTH);
        assert_eq!(request, custom_body(expiry));
        // A UserStatus without its CustomStatus falls back to the submitted value.
        reply(custom.get_mut(), &identity("self"), "");
        wait_status.recv_timeout(Duration::from_secs(5)).unwrap();
        let stale = user_status("Stale", None);
        reply(
            held_presence.get_mut(),
            &presence_report(&[("self", 1, Some(&stale))]),
            "",
        );
        let event = frame(&json!([[
            2,
            live_message("one", "status-echo", 31, "Channel remains live")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", event.len()).unwrap();
        poll.get_mut().write_all(&event).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        projected.send(()).unwrap();

        let (mut clear, body) = next_rpc_with_body(&listener, "set_custom_status", AUTH);
        let mut expected = Vec::new();
        number(&mut expected, 3, 0);
        part(&mut expected, 100, HEADER);
        assert_eq!(body, expected);
        reply(clear.get_mut(), &identity("self"), "");

        let (mut dnd, body) = next_rpc_with_body(&listener, "set_dnd_duration", AUTH);
        let duration = crate::protobuf::read_field(&body).unwrap().varint;
        let remaining = requested_end - realtime().timestamp_micros();
        assert!((i64::try_from(duration).unwrap() - remaining).abs() < 5_000_000);
        assert_eq!(body, dnd_body(duration, 1));
        reply(
            dnd.get_mut(),
            &own_status(Some(false), Some((2, Some(server_end as u64)))),
            "",
        );

        respond(
            &listener,
            "set_dnd_duration",
            AUTH,
            &dnd_body(0, 2),
            &own_status(Some(true), Some((1, None))),
        );
        let (mut refused, body) = next_rpc_with_body(&listener, "set_presence_shared", AUTH);
        assert_eq!(body, sharing_body(false));
        refused
            .get_mut()
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();

        respond(
            &listener,
            "set_dnd_duration",
            AUTH,
            &dnd_body(0, 1),
            &identity("self"),
        );
        respond(
            &listener,
            "set_presence_shared",
            AUTH,
            &sharing_body(true),
            &identity("self"),
        );
        let mut beat = heartbeat_request(&listener, AUTH, true);
        reply(beat.get_mut(), &[], "");
        let mut ping = forward(&listener, "synthetic", AUTH, "2", "2", ACTIVE);
        reply(ping.get_mut(), &[], "");
        resume.send(()).unwrap();
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_presence(bootstrap(), transport, cookies, Duration::from_secs(60))
        .unwrap();
    time::timeout(Duration::from_secs(14), async {
        presence_held.await.unwrap();
        let stream = live(&owner);
        let lease = attach(&owner, "session", "1").await;
        successful(hint(&owner, "session", &lease, "1", json!({"type":"reportActivity","active":true})).await);
        let status = json!({"type":"setStatus","status":{"text":"Focused","emoji":"✨",
            "customEmoji":{"id":"custom","shortcode":"focus","imageToken":"opaque"},"expiresAt":date(expiry)}});
        let receipt = successful(receive(send(&owner, "custom", status.clone())).await);
        assert_eq!(receipt["state"], "succeeded");
        assert_eq!(successful(receive(send(&owner, "custom", status)).await), receipt);
        applied.send(()).unwrap();
        wait_presence.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events.iter().any(|event| event["type"] == "presenceChanged" && event["member"] == "self")
                && events.iter().any(|event| event["message"]["id"] == "status-echo") { break; }
            time::sleep(Duration::from_millis(5)).await;
        }
        let custom_events: Vec<_> = events.iter().filter(|event| event["type"] == "statusChanged").collect();
        assert_eq!(custom_events.len(), 1);
        assert_eq!(custom_events[0]["status"], json!({"text":"Focused","emoji":"✨", "customEmojiShortcode":"focus",
            "customEmoji":{"id":"custom","shortcode":"focus","imageToken":"opaque"},"expiresAt":date(expiry)}));
        successful(receive(send(&owner, "clear", json!({"type":"setStatus","status":{"customEmojiShortcode":"legacy"}}))).await);
        successful(receive(send(&owner, "dnd", json!({"type":"setAvailability","availability":{"type":"doNotDisturb","until":date(requested_end)}}))).await);
        assert_failure(receive(send(&owner, "away-failed", setting("away"))).await, "providerFailure");
        successful(receive(send(&owner, "automatic", setting("automatic"))).await);
        active.await.unwrap();
        collect(&stream, &mut events);
        assert_eq!(events.iter().filter(|event| event["type"] == "statusChanged").count(), 2);
        assert!(events.iter().any(|event| event["type"] == "statusChanged" && event.get("status") == Some(&Value::Null)));
        let states: Vec<_> = events.iter().filter(|event| event["type"] == "availabilityChanged").map(|event| event["availability"].clone()).collect();
        assert_eq!(states, [json!({"type":"doNotDisturb","until":date(server_end)}), json!({"type":"automatic"}), json!({"type":"automatic"})]);
        let snapshot = live(&owner);
        let decoded = EventPage::decode(&snapshot.initial_page).unwrap();
        let snapshot: Vec<Value> = serde_json::from_str(decoded.snapshot.unwrap().get()).unwrap();
        assert!(snapshot.iter().any(|event| event["availability"]["type"] == "automatic"));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn explicit_away_cancels_a_held_automatic_read() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let (read_started, held) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        opened.send(()).unwrap();
        let mut beat = heartbeat_request(&listener, AUTH, true);
        reply(beat.get_mut(), &[], "");
        let mut active = forward(&listener, "synthetic", AUTH, "0", "2", ACTIVE);
        reply(active.get_mut(), &[], "");
        let mut read = next_rpc(&listener, "get_self_user_status", AUTH);
        read_started.send(()).unwrap();
        let (mut dnd, body) = next_rpc_with_body(&listener, "set_dnd_duration", AUTH);
        assert_eq!(body, dnd_body(0, 1));
        assert_eq!(
            read.read(&mut [0]).unwrap(),
            0,
            "the write invalidates a held automatic read"
        );
        reply(dnd.get_mut(), &identity("self"), "");
        respond(
            &listener,
            "set_presence_shared",
            AUTH,
            &sharing_body(false),
            &identity("self"),
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_activity_interval(
            bootstrap(),
            transport,
            cookies,
            Duration::from_millis(350),
        )
        .unwrap();
    time::timeout(Duration::from_secs(10), async {
        ready.await.unwrap();
        let lease = attach(&owner, "session", "1").await;
        successful(
            hint(
                &owner,
                "session",
                &lease,
                "1",
                json!({"type":"reportActivity","active":true}),
            )
            .await,
        );
        held.await.unwrap();
        let stream = live(&owner);
        successful(receive(send(&owner, "away", setting("away"))).await);
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "availabilityChanged")
                .map(|event| &event["availability"])
                .collect::<Vec<_>>(),
            [&json!({"type":"away"})]
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) fn bootstrap() -> GoogleStart {
    GoogleStart {
        account: "cache".into(),
        revision: "initial:cache".into(),
        account_index: Some(2),
        user_agent: "fixture".into(),
        api_key: "fixture".into(),
        xsrf_token: Some("test".into()),
        punctual_key: None,
        batch: None,
    }
}

pub(super) fn boot(
    listener: &TcpListener,
    shared: bool,
    items: &[Vec<u8>],
) -> BufReader<TcpStream> {
    respond(
        listener,
        "get_self_user_status",
        "AUTH=original",
        &[],
        &own_status(Some(shared), Some((1, None))),
    );
    register(listener);
    let (mut poll, _) = handshake(listener);
    poll.get_mut().write_all(b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
    let mut ping = forward(listener, "synthetic", AUTH, "0", "1", ACTIVE);
    reply(ping.get_mut(), &[], "");
    respond(
        listener,
        "paginated_world",
        AUTH,
        WORLD_REQUEST,
        &directory_page(20, items),
    );
    poll
}

fn send(owner: &EmbeddedHost, id: &str, command: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "sendCommand",
        json!({"operationID":id,"command":command}),
        context("session"),
    )
}

fn setting(kind: &str) -> Value {
    json!({"type":"setAvailability","availability":{"type":kind}})
}

pub(super) fn live(owner: &EmbeddedHost) -> LiveEventStream {
    owner
        .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
        .unwrap()
        .unwrap()
}

pub(super) fn collect(stream: &LiveEventStream, output: &mut Vec<Value>) {
    while let LiveEventPoll::Frame(frame) = stream.try_next() {
        output.extend(
            EventPage::decode(&frame)
                .unwrap()
                .events
                .iter()
                .map(|event| serde_json::from_str::<Value>(event.event.get()).unwrap()),
        );
    }
}

pub(super) fn date(micros: i64) -> String {
    let precision = if micros % 1_000 == 0 {
        chrono::SecondsFormat::Millis
    } else {
        chrono::SecondsFormat::Micros
    };
    DateTime::from_timestamp_micros(micros)
        .unwrap()
        .to_rfc3339_opts(precision, true)
}

fn realtime() -> DateTime<Utc> {
    std::time::SystemTime::now().into()
}

fn custom_body(expiry: i64) -> Vec<u8> {
    let mut custom = Vec::new();
    part(&mut custom, 1, b"custom");
    part(&mut custom, 3, b"focus");
    let mut emoji = Vec::new();
    part(&mut emoji, 1, "✨".as_bytes());
    part(&mut emoji, 2, &custom);
    let mut status = Vec::new();
    part(&mut status, 1, b"Focused");
    part(&mut status, 4, &emoji);
    let mut body = Vec::new();
    part(&mut body, 1, &status);
    number(&mut body, 2, expiry as u64);
    part(&mut body, 100, HEADER);
    body
}

fn dnd_body(duration: u64, current: u64) -> Vec<u8> {
    let mut body = Vec::new();
    number(&mut body, 1, duration);
    number(&mut body, 2, current);
    part(&mut body, 100, HEADER);
    body
}

fn sharing_body(shared: bool) -> Vec<u8> {
    let mut body = Vec::new();
    number(&mut body, 1, u64::from(shared));
    part(&mut body, 100, HEADER);
    body
}
