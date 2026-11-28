use super::{
    managed_commands::{assert_failure, context, receive, successful},
    *,
};
use crate::service_wire::{
    ReplyResult,
    host::runtime::{EmbeddedHost, GoogleStart},
};

const INACTIVE: &str = "[null,[2,null,2,null,4,true]]";
pub(super) const ACTIVE: &str = "[null,[1,null,1,null,1,true]]";
const FIRST: &str = "[null,null,null,null,null,null,null,[[[[\"one\"]]]]]";
const SECOND: &str = "[null,null,null,null,null,null,null,[[[[\"two\"]]]]]";

#[tokio::test]
async fn attached_activity_replays_only_the_current_union_without_holding_the_poll() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, poll_ready) = oneshot::channel();
    let (waiting, first_forward) = oneshot::channel();
    let (released, allow_reply) = mpsc::channel();
    let (both, subscriptions_ready) = oneshot::channel();
    let (replayed, replay_ready) = oneshot::channel();
    let (replace_session, allow_reconnect) = mpsc::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(&listener, &[]);
        directory_response(&listener, 30);
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        opened.send(()).unwrap();

        let mut first = forward(&listener, "synthetic", "AUTH=registered", "0", "2", FIRST);
        waiting.send(()).unwrap();
        let echo = frame(&json!([[
            2,
            live_message("one", "echo", 31, "Live while subscribing")
        ]]));
        reply(poll.get_mut(), &echo, "");
        let (mut rollover, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        assert_eq!(parameter(&request.target, "AID"), "2");
        allow_reply.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            first.get_mut(),
            &[],
            "Set-Cookie: AUTH=forward; Path=/u/2/\r\n",
        );
        let mut second = forward(&listener, "synthetic", "AUTH=forward", "2", "3", SECOND);
        reply(second.get_mut(), &[], "");
        both.send(()).unwrap();

        allow_reconnect
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        reply(rollover.get_mut(), &frame(&json!([[3, ["close"]]])), "");
        open_poll_with_session(
            &listener,
            "AUTH=forward",
            "replacement",
            &frame(&json!([[4, ["noop"]]])),
        );
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=registered",
            &[],
            &identity("self"),
        );
        directory_response(&listener, 31);

        // The fresh channel may consume an already buffered noop first.
        // Its follow-on poll and the forward POST can reach the server in either order.
        let (socket, request) = accept(&listener);
        let (poll, mut second, request) = if request.method == "GET" {
            let (second, request) = accept(&listener);
            (Some(socket), second, request)
        } else {
            (None, socket, request)
        };
        check_forward(
            &mut second,
            &request,
            "replacement",
            "AUTH=registered",
            None,
            "2",
            SECOND,
        );
        reply(second.get_mut(), &[], "");
        replayed.send(()).unwrap();
        if let Some(mut poll) = poll {
            assert_eq!(poll.read(&mut [0]).unwrap(), 0);
        }
    });
    owner
        .start_loopback(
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
        )
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        poll_ready.await.unwrap();
        let one = attach(&owner, "one", "1").await;
        let two = attach(&owner, "two", "1").await;
        let stream = owner
            .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        assert_failure(
            watch_group(&owner, "two", &one, "1", "space/one").await,
            "clientAttachmentExpired",
        );
        assert_failure(
            watch_group(&owner, "one", &one, "1", "space/foreign").await,
            "invalidRequest",
        );
        successful(watch_group(&owner, "one", &one, "2", "space/one").await);
        first_forward.await.unwrap();
        assert_failure(
            watch_group(&owner, "one", &one, "2", "space/two").await,
            "operationConflict",
        );
        successful(watch_group(&owner, "one", &one, "1", "space/two").await);
        assert_eq!(attach(&owner, "one", "1").await, one);
        successful(watch_group(&owner, "two", &two, "1", "space/two").await);
        let mut seen = Vec::new();
        while seen.is_empty() {
            read_messages(&stream, &mut seen);
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(seen, [("echo".into(), true)]);
        released.send(()).unwrap();
        subscriptions_ready.await.unwrap();
        assert_ne!(attach(&owner, "one", "2").await, one);
        assert_failure(
            watch_group(&owner, "one", &one, "3", "space/one").await,
            "clientAttachmentExpired",
        );
        replace_session.send(()).unwrap();
        replay_ready.await.unwrap();
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn heartbeat_pairs_with_the_current_channel_and_respects_verified_availability() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (poll_open, ready) = oneshot::channel();
    let (heartbeat_open, held) = oneshot::channel();
    let (stopped, inactive) = oneshot::channel();
    let current: DateTime<Utc> = std::time::SystemTime::now().into();
    let dnd_until = current + chrono::TimeDelta::minutes(5);
    let server = thread::spawn(move || {
        let automatic = own_status(Some(true), Some((1, None)));
        let away = own_status(Some(false), Some((1, None)));
        let dnd = own_status(
            Some(true),
            Some((2, Some(dnd_until.timestamp_micros() as u64))),
        );
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &automatic,
        );
        open_poll(&listener, &[]);
        directory_response(&listener, 30);
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        poll_open.send(()).unwrap();

        let mut first = heartbeat_request(&listener, "AUTH=registered", true);
        reply(
            first.get_mut(),
            &[],
            "Set-Cookie: AUTH=heartbeat; Path=/u/2/\r\n",
        );
        let mut active = forward(&listener, "synthetic", "AUTH=heartbeat", "0", "2", ACTIVE);
        reply(active.get_mut(), &[], "");

        let incomplete = own_status(Some(true), None);
        for status in [&dnd, &away, &incomplete, &automatic] {
            // Any heartbeat or forward while Away or Do not disturb is a
            // different request here and fails the checked RPC dispatch.
            respond(
                &listener,
                "get_self_user_status",
                "AUTH=heartbeat",
                &[],
                status,
            );
        }
        let mut busy = heartbeat_request(&listener, "AUTH=heartbeat", true);
        heartbeat_open.send(()).unwrap();
        assert_eq!(
            busy.read(&mut [0]).unwrap(),
            0,
            "a device lock must cancel the held active round"
        );
        let mut away = heartbeat_request(&listener, "AUTH=heartbeat", false);
        reply(away.get_mut(), &[], "");
        let mut ping = forward(&listener, "synthetic", "AUTH=heartbeat", "0", "3", INACTIVE);
        reply(ping.get_mut(), &[], "");
        stopped.send(()).unwrap();
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_activity_interval(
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
            Duration::from_millis(500),
        )
        .unwrap();
    time::timeout(Duration::from_secs(9), async {
        ready.await.unwrap();
        let stream = owner.control(|host| host.open_live_events(EVENTS, TRUSTED, now())).unwrap().unwrap();
        let lease = attach(&owner, "session", "1").await;
        successful(hint(&owner, "session", &lease, "1", json!({"type":"reportActivity","active":true})).await);
        held.await.unwrap();
        let mut availability = availability_events(&stream.initial_page);
        while let LiveEventPoll::Frame(frame) = stream.try_next() {
            availability.extend(availability_events(&frame));
        }
        assert_eq!(availability, [
            json!({"type":"automatic"}),
            json!({"type":"doNotDisturb","until":dnd_until.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)}),
            json!({"type":"away"}),
            json!({"type":"automatic"}),
        ]);
        successful(hint(&owner, "session", &lease, "2", json!({"type":"reportActivity","active":false})).await);
        inactive.await.unwrap();
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn availability_events(frame: &[u8]) -> Vec<Value> {
    let page = EventPage::decode(frame).unwrap();
    let events: Vec<Value> = match page.snapshot {
        Some(snapshot) => serde_json::from_str(snapshot.get()).unwrap(),
        None => page
            .events
            .iter()
            .map(|event| serde_json::from_str(event.event.get()).unwrap())
            .collect(),
    };
    events
        .into_iter()
        .filter_map(|event| {
            (event["type"] == "availabilityChanged").then(|| event["availability"].clone())
        })
        .collect()
}

#[tokio::test]
async fn replacement_sid_cancels_heartbeat_before_the_new_channel_finishes_opening() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (first_poll, ready) = oneshot::channel();
    let (reported, resumed) = oneshot::channel();
    let server = thread::spawn(move || {
        let automatic = own_status(Some(true), Some((1, None)));
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &automatic,
        );
        open_poll(&listener, &[]);
        directory_response(&listener, 30);
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "SID"), "synthetic");
        first_poll.send(()).unwrap();
        let mut old = heartbeat_request(&listener, "AUTH=registered", true);

        poll.get_mut().write_all(b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"replacement\"]]]\r\nContent-Length: 1\r\nConnection: close\r\n\r\n").unwrap();
        let mut initial = forward(
            &listener,
            "replacement",
            "AUTH=registered",
            "0",
            "0",
            ACTIVE,
        );
        assert_eq!(old.read(&mut [0]).unwrap(), 0);
        reply(initial.get_mut(), &[], "");
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=registered",
            &[],
            &automatic,
        );
        directory_response(&listener, 30);
        let mut heartbeat = heartbeat_request(&listener, "AUTH=registered", true);
        reply(heartbeat.get_mut(), &[], "");
        let mut ping = forward(
            &listener,
            "replacement",
            "AUTH=registered",
            "0",
            "1",
            ACTIVE,
        );
        reply(ping.get_mut(), &[], "");
        reported.send(()).unwrap();
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(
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
        resumed.await.unwrap();
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) fn heartbeat_request(
    listener: &TcpListener,
    auth: &str,
    active: bool,
) -> BufReader<TcpStream> {
    let (socket, payload) = next_rpc_with_body(listener, "heartbeat", auth);
    let state = if active { 1 } else { 2 };
    assert_eq!(
        payload,
        [
            10, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71, 18, 2, 8, state
        ]
    );
    socket
}

pub(super) fn own_status(shared: Option<bool>, dnd: Option<(u64, Option<u64>)>) -> Vec<u8> {
    let mut user = Vec::new();
    part(&mut user, 1, b"self");
    let mut status = Vec::new();
    part(&mut status, 1, &user);
    if let Some((state, expiry)) = dnd {
        let mut settings = Vec::new();
        number(&mut settings, 1, state);
        if let Some(expiry) = expiry {
            number(&mut settings, 2, expiry);
        }
        part(&mut status, 2, &settings);
    }
    if let Some(shared) = shared {
        number(&mut status, 5, shared as u64);
    }
    let mut response = Vec::new();
    part(&mut response, 1, &status);
    response
}

fn directory_response(listener: &TcpListener, revision: u64) {
    respond(
        listener,
        "paginated_world",
        "AUTH=registered",
        WORLD_REQUEST,
        &directory_page(
            20,
            &[
                world_item("one", revision, false),
                world_item("two", 22, false),
            ],
        ),
    );
}

pub(super) fn forward(
    listener: &TcpListener,
    sid: &str,
    auth: &str,
    aid: &str,
    offset: &str,
    event: &str,
) -> BufReader<TcpStream> {
    let (mut socket, request) = accept(listener);
    check_forward(&mut socket, &request, sid, auth, Some(aid), offset, event);
    socket
}

fn check_forward(
    socket: &mut BufReader<TcpStream>,
    request: &Request,
    sid: &str,
    auth: &str,
    aid: Option<&str>,
    offset: &str,
    event: &str,
) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("cookie"), auth);
    assert_eq!(parameter(&request.target, "SID"), sid);
    if let Some(aid) = aid {
        assert_eq!(parameter(&request.target, "AID"), aid);
    }
    let mut bytes = vec![0; request.header("content-length").parse().unwrap()];
    socket.read_exact(&mut bytes).unwrap();
    let form = reqwest::Url::parse(&format!(
        "http://localhost/?{}",
        String::from_utf8(bytes).unwrap()
    ))
    .unwrap();
    let fields: Vec<_> = form.query_pairs().collect();
    assert_eq!(
        fields,
        [
            ("count".into(), "1".into()),
            ("ofs".into(), offset.into()),
            ("req0_data".into(), event.into())
        ]
    );
}

async fn control(
    owner: &EmbeddedHost,
    session: &str,
    operation: &str,
    payload: Value,
) -> ReplyResult {
    let current: DateTime<Utc> = std::time::SystemTime::now().into();
    let deadline = (current + chrono::TimeDelta::seconds(20))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let request = json!({"header": {
        "version":{"major":1,"minor":0}, "requestID":"activity", "deadline":deadline,
        "accountID":"cache", "accountRevision":"initial:cache"
    }, "operation":operation, "payload":payload});
    receive(
        owner
            .request(serde_json::to_vec(&request).unwrap(), context(session))
            .unwrap(),
    )
    .await
}

pub(super) async fn attach(owner: &EmbeddedHost, session: &str, generation: &str) -> String {
    successful(
        control(
            owner,
            session,
            "attachAccountClient",
            json!({"generation":generation}),
        )
        .await,
    )["id"]
        .as_str()
        .unwrap()
        .into()
}

pub(super) async fn watch_group(
    owner: &EmbeddedHost,
    session: &str,
    lease: &str,
    sequence: &str,
    id: &str,
) -> ReplyResult {
    hint(
        owner,
        session,
        lease,
        sequence,
        json!({"type":"watchConversationActivity","conversationID":id}),
    )
    .await
}

pub(super) async fn hint(
    owner: &EmbeddedHost,
    session: &str,
    lease: &str,
    sequence: &str,
    command: Value,
) -> ReplyResult {
    control(
        owner,
        session,
        "sendHint",
        json!({"attachmentID":lease,"sequence":sequence,"command":command}),
    )
    .await
}
