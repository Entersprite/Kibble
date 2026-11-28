use super::{
    recovery::{number, part},
    *,
};
use crate::service_wire::host::{GoogleStartupError, ProviderHandle};
use base64::{Engine, engine::general_purpose::STANDARD};

const WORLD_REQUEST: &[u8] = &[
    10, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71, 18, 3, 8, 231, 7, 40, 1,
];
const USER_REQUEST: &[u8] = &[
    10, 4, 8, 10, 16, 20, 16, 100, 24, 232, 7, 162, 6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
];
const GROUP_REQUEST: &[u8] = &[
    10, 7, 10, 5, 10, 3, 111, 110, 101, 18, 4, 8, 7, 16, 30, 24, 100, 32, 232, 7, 162, 6, 9, 16, 3,
    24, 138, 205, 255, 142, 131, 71,
];

#[cfg(feature = "service-runtime")]
mod managed_actions;
#[cfg(feature = "service-runtime")]
mod managed_activity;
#[cfg(feature = "service-runtime")]
mod managed_apps;
#[cfg(feature = "service-runtime")]
mod managed_authentication;
#[cfg(feature = "service-runtime")]
mod managed_batch;
#[cfg(feature = "service-runtime")]
mod managed_blocked;
#[cfg(feature = "service-runtime")]
mod managed_call_driver;
#[cfg(feature = "service-runtime")]
mod managed_call_interaction;
#[cfg(feature = "service-runtime")]
mod managed_calls;
#[cfg(feature = "service-runtime")]
mod managed_cards;
#[cfg(feature = "service-runtime")]
mod managed_commands;
#[cfg(feature = "service-runtime")]
mod managed_conversation_writes;
#[cfg(feature = "service-runtime")]
mod managed_conversion;
#[cfg(feature = "service-runtime")]
mod managed_device_lifecycle;
#[cfg(feature = "service-runtime")]
mod managed_direct_opening;
#[cfg(feature = "service-runtime")]
mod managed_directory;
#[cfg(feature = "service-runtime")]
mod managed_drafts;
#[cfg(feature = "service-runtime")]
mod managed_followed;
#[cfg(feature = "service-runtime")]
mod managed_history;
#[cfg(feature = "service-runtime")]
mod managed_incoming_calls;
#[cfg(feature = "service-runtime")]
mod managed_management;
#[cfg(feature = "service-runtime")]
mod managed_meeting_links;
#[cfg(feature = "service-runtime")]
mod managed_notifications;
#[cfg(feature = "service-runtime")]
mod managed_own_status;
#[cfg(feature = "service-runtime")]
mod managed_people;
#[cfg(feature = "service-runtime")]
mod managed_pins;
#[cfg(feature = "service-runtime")]
mod managed_presence;
#[cfg(feature = "service-runtime")]
mod managed_profiles;
#[cfg(feature = "service-runtime")]
mod managed_reads;
#[cfg(feature = "service-runtime")]
mod managed_room_metadata;
#[cfg(feature = "service-runtime")]
mod managed_roster;
#[cfg(feature = "service-runtime")]
mod managed_scheduled;
#[cfg(feature = "service-runtime")]
mod managed_search;
#[cfg(feature = "service-runtime")]
mod managed_space_email;
#[cfg(feature = "service-runtime")]
mod managed_stars;
#[cfg(feature = "service-runtime")]
mod managed_transfers;
#[cfg(feature = "service-runtime")]
mod managed_typing;
#[cfg(feature = "service-runtime")]
mod managed_webhooks;

#[cfg(feature = "service-runtime")]
fn submit_control(
    owner: &crate::service_wire::host::runtime::EmbeddedHost,
    id: &str,
    operation: &str,
    payload: Value,
    session: crate::service_wire::host::runtime::RequestContext,
) -> crate::service_wire::host::runtime::PendingRequest {
    let current: DateTime<Utc> = std::time::SystemTime::now().into();
    let deadline = (current + chrono::TimeDelta::seconds(15))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let request = json!({"header":{"version":{"major":1,"minor":0},"requestID":id,"deadline":deadline,
        "accountID":"cache","accountRevision":"initial:cache"},"operation":operation,"payload":payload});
    owner
        .request(serde_json::to_vec(&request).unwrap(), session)
        .unwrap()
}

#[cfg(feature = "service-runtime")]
#[tokio::test]
async fn embedded_owner_serves_control_while_provider_bootstraps_and_drains_on_stop() {
    use crate::service_wire::host::runtime::{EmbeddedHost, Error as RuntimeError, GoogleStart};

    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let bootstrap = |revision: &str| GoogleStart {
        account: "cache".into(),
        revision: revision.into(),
        account_index: Some(2),
        user_agent: "fixture".into(),
        api_key: "fixture".into(),
        xsrf_token: Some("test".into()),
        punctual_key: None,
        batch: None,
    };
    let cookies = || {
        let mut cookies = Cookies::new(address);
        cookies.prefix = "/u/2/";
        cookies
    };
    let (rejected_listener, rejected) = fixture();
    assert!(matches!(
        owner.start_loopback(bootstrap("stale"), rejected, cookies()),
        Err(RuntimeError::Provider(ProviderIngressError::Inactive))
    ));
    rejected_listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(rejected_listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    let (world_pending, wait_world) = oneshot::channel();
    let (send_world, release_world) = mpsc::channel();
    let (poll_pending, wait_poll) = oneshot::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(&listener, &[]);
        let (mut socket, body) =
            next_rpc_with_body(&listener, "paginated_world", "AUTH=registered");
        assert_eq!(body, WORLD_REQUEST);
        world_pending.send(()).unwrap();
        release_world.recv_timeout(Duration::from_secs(5)).unwrap();
        let directory = directory_page(20, &[world_item("one", 30, false)]);
        reply(socket.get_mut(), STANDARD.encode(directory).as_bytes(), "");
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        assert_eq!(request.header("cookie"), "AUTH=registered");
        poll_pending.send(()).unwrap();
        assert_eq!(
            poll.read(&mut [0]).unwrap(),
            0,
            "stopping drops the held request"
        );
    });
    owner
        .start_loopback(bootstrap("initial:cache"), transport, cookies())
        .unwrap();
    time::timeout(Duration::from_secs(5), wait_world)
        .await
        .unwrap()
        .unwrap();
    let watch = |context: Session<'static>| {
        let bytes = owner
            .control(move |host| {
                host.account_snapshot(
                    br#"{
            "header":{"version":{"major":1,"minor":0},"requestID":"accounts"},
            "operation":"watchAccounts","payload":{}}"#,
                    context,
                    now(),
                )
            })
            .unwrap()
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["accounts"].clone()
    };
    let accounts = watch(TRUSTED);
    let runtime_id = accounts[0]["runtimeID"].as_str().unwrap();
    assert_eq!(accounts[0]["isReady"], false);
    assert_eq!(accounts[0]["connection"]["type"], "connecting");
    assert_eq!(
        watch(Session {
            account_grants: &[],
            ..TRUSTED
        }),
        json!([])
    );
    let stream = owner
        .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
        .unwrap()
        .unwrap();
    send_world.send(()).unwrap();
    time::timeout(Duration::from_secs(5), wait_poll)
        .await
        .unwrap()
        .unwrap();
    let ready = watch(TRUSTED);
    assert_eq!(ready[0]["runtimeID"], runtime_id);
    assert_eq!(ready[0]["isReady"], true);
    assert_eq!(ready[0]["connection"]["type"], "connected");
    let baseline = next_page(&stream);
    assert_eq!(baseline[0]["conversations"][0]["id"], "space/one");
    assert_eq!(next_page(&stream)[0]["syncStatus"]["phase"], "ready");
    assert_eq!(
        next_page(&stream),
        [json!({"type":"connectionStateChanged","state":{"type":"connected"}})]
    );
    owner.stop_google("cache".into()).unwrap();
    let stopped = watch(TRUSTED);
    assert!(stopped[0].get("runtimeID").is_none());
    assert_eq!(stopped[0]["connection"]["type"], "disconnected");
    assert!(matches!(stream.try_next(), LiveEventPoll::Closed));
    drop(owner);
    assert!(ControlHost::open_writable(&directory.0, "fixture".into()).is_ok());
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_establishes_a_verified_baseline_and_merges_the_partial_directory() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    seed_cache(&host, &provider);
    let listen = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let session = session(&host, &provider);
    let (_stop, signals) = signals();
    let (pending, world_waiting) = oneshot::channel();
    let (release, receive) = mpsc::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(&listener, &frame(&json!([[2, ["stop"]]])));
        let (mut world, bytes) =
            next_rpc_with_body(&listener, "paginated_world", "AUTH=registered");
        assert_eq!(bytes, WORLD_REQUEST);
        pending.send(()).unwrap();
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        let directory = directory_page(
            20,
            &[world_item("one", 30, false), world_item("hidden", 70, true)],
        );
        reply(world.get_mut(), STANDARD.encode(directory).as_bytes(), "");
    });
    let (result, ()) = time::timeout(Duration::from_secs(7), async {
        tokio::join!(session.run_synchronized(&transport, &mut cookies, signals, now), async {
            world_waiting.await.unwrap();
            assert_eq!(host.borrow_mut().provider_checkpoint(&provider).unwrap(), None);
            host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
                id: "local-read",
                events: &[br#"{"type":"readStateChanged","conversationID":"space/one","lastReadAt":"2026-09-21T14:14:00.000Z","unread":0}"#],
                previous_checkpoint: None, checkpoint: None, is_live: true,
            }, now()).unwrap();
            release.send(()).unwrap();
        })
    }).await.unwrap();
    assert_eq!(result, stopped());
    assert_eq!(
        recovery::cursor(&host, &provider),
        json!({"baseline":true,"groups":{"space/one":30},"identity":"self","user":20,"version":1})
    );
    let _read = next_page(&listen);
    let bootstrap = next_page(&listen);
    assert_eq!(
        bootstrap[0]["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["space/cached-only", "space/one"]
    );
    let row = &bootstrap[0]["conversations"][1];
    assert_eq!(row["title"], "Local title");
    assert_eq!(row["readPosition"], "2026-09-21T14:14:00.000Z");
    assert_eq!(row["hasUnread"], false);
    assert_eq!(row["repliesEnabled"], true);
    assert_eq!(row["notificationLevel"], "provider:78");
    assert_eq!(bootstrap[1]["member"]["displayName"], "Cached profile");
    assert_eq!(bootstrap[2], json!({"type":"historyInvalidated"}));
    assert_eq!(next_page(&listen)[0]["syncStatus"]["phase"], "ready");
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_recovers_changed_scopes_before_reading_the_held_channel() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let listen = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let session = session(&host, &provider);
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(
            &listener,
            &frame(&json!([
                [2, live_message("new", "unproved-live", 8, "Still live")],
                [3, ["stop"]],
            ])),
        );
        respond(
            &listener,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory_page(
                20,
                &[world_item("one", 30, false), world_item("new", 9, false)],
            ),
        );
        respond(
            &listener,
            "catch_up_user",
            "AUTH=registered",
            USER_REQUEST,
            &recovery::page(1, &[]),
        );
        respond(
            &listener,
            "catch_up_group",
            "AUTH=registered",
            GROUP_REQUEST,
            &recovery::page(1, &[]),
        );
    });
    let result = time::timeout(
        Duration::from_secs(7),
        session.run_synchronized(&transport, &mut cookies, signals, now),
    )
    .await
    .unwrap();
    assert_eq!(result, stopped());
    assert_eq!(
        recovery::cursor(&host, &provider),
        json!({"baseline":true,"groups":{"space/one":30,"space/new":9},"identity":"self","user":20,"version":1})
    );
    let bootstrap = next_page(&listen);
    assert!(
        !bootstrap
            .iter()
            .any(|event| event["type"] == "historyInvalidated")
    );
    assert_eq!(
        next_page(&listen),
        [json!({"type":"historyInvalidated","conversationIDs":["space/new"]})]
    );
    assert_eq!(next_page(&listen)[0]["syncStatus"]["phase"], "ready");
    assert_eq!(next_page(&listen)[0]["message"]["id"], "unproved-live");
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_quarantines_a_cookie_identity_that_differs_from_the_registry() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let session = session(&host, &provider);
    let (_stop, signals) = signals();
    let (finished, check) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("another-user"),
        );
        let _ = check.recv_timeout(Duration::from_secs(5));
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let result = time::timeout(
        Duration::from_secs(4),
        session.run_synchronized(&transport, &mut cookies, signals, now),
    )
    .await
    .unwrap();
    assert_eq!(result, Err(GoogleStartupError::AccountMismatch));
    assert_eq!(
        host.borrow_mut().provider_checkpoint(&provider),
        Err(ProviderIngressError::Inactive)
    );
    assert_eq!(sequence(&host), 1);
    let replacement = host.borrow_mut().open_provider("cache", now()).unwrap();
    assert_eq!(recovery::raw_cursor(&host, &replacement), recovery::CURSOR);
    finished.send(()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn reconnect_recovers_behind_the_replacement_poll_and_skips_proven_overlap() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let session = session(&host, &provider);
    let (_stop, signals) = signals();
    let (catching_up, waiting) = oneshot::channel();
    let (reply_to_catch_up, permitted) = mpsc::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(
            &listener,
            &frame(&json!([[4, live_message("one", "first", 11, "First")]])),
        );
        respond(
            &listener,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory_page(10, &[world_item("one", 7, false)]),
        );

        let (mut rollover, read) = accept(&listener);
        assert_eq!(parameter(&read.target, "RID"), "rpc");
        assert_eq!(parameter(&read.target, "SID"), "synthetic");
        assert_eq!(parameter(&read.target, "AID"), "4");
        reply(rollover.get_mut(), &frame(&json!([[5, ["close"]]])), "");
        drop(rollover);

        open_poll_with_session(
            &listener,
            "AUTH=registered",
            "replacement",
            &frame(&json!([
                [6, live_message("one", "during-outage", 15, "Stale overlap")],
                [
                    7,
                    live_message("one", "at-watermark", 30, "Keep the boundary")
                ],
                [9, live_message("one", "after-reconnect", 31, "New event")],
            ])),
        );
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=registered",
            &[],
            &identity("self"),
        );
        respond(
            &listener,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory_page(10, &[world_item("one", 30, false)]),
        );
        let (mut catch_up, body) =
            next_rpc_with_body(&listener, "catch_up_group", "AUTH=registered");
        assert_eq!(
            body,
            [
                10, 7, 10, 5, 10, 3, 111, 110, 101, 18, 4, 8, 11, 16, 30, 24, 100, 32, 232, 7, 162,
                6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71
            ]
        );
        catching_up.send(()).unwrap();
        permitted.recv_timeout(Duration::from_secs(5)).unwrap();
        let response = recovery::page(
            1,
            &[recovery::message_event(
                7,
                15,
                "one",
                "during-outage",
                false,
            )],
        );
        reply(catch_up.get_mut(), &response, "");
        let (mut rollover, read) = accept(&listener);
        assert_eq!(parameter(&read.target, "SID"), "replacement");
        assert_eq!(parameter(&read.target, "AID"), "9");
        reply(rollover.get_mut(), &frame(&json!([[10, ["stop"]]])), "");
    });
    let mut messages = Vec::new();
    let (exit, ()) = time::timeout(Duration::from_secs(7), async {
        tokio::join!(
            session.run_synchronized(&transport, &mut cookies, signals, now),
            async {
                waiting.await.unwrap();
                assert_eq!(
                    recovery::cursor(&host, &provider)["groups"]["space/one"],
                    11
                );
                read_messages(&events, &mut messages);
                assert_eq!(messages, [("first".into(), true)]);
                reply_to_catch_up.send(()).unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(exit, stopped());
    read_messages(&events, &mut messages);
    assert_eq!(
        messages,
        [
            ("first".into(), true),
            ("during-outage".into(), false),
            ("at-watermark".into(), true),
            ("after-reconnect".into(), true)
        ]
    );
    assert_eq!(
        recovery::cursor(&host, &provider)["groups"]["space/one"],
        31
    );
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancellation_drops_the_held_poll_without_committing_its_live_prefix() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let session = session(&host, &provider);
    let (stop, signals) = signals();
    let (requested, waiting) = oneshot::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(
            &listener,
            &frame(&json!([[
                4,
                live_message("one", "held", 11, "Held behind HTTP")
            ]])),
        );
        let (mut world, body) = next_rpc_with_body(&listener, "paginated_world", "AUTH=registered");
        assert_eq!(body, WORLD_REQUEST);
        requested.send(()).unwrap();
        assert_eq!(world.read(&mut [0u8; 1]).unwrap(), 0);
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let (exit, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(
            session.run_synchronized(&transport, &mut cookies, signals, now),
            async {
                waiting.await.unwrap();
                assert_eq!(sequence(&host), 1);
                stop.send(true).unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(exit, Ok(Exit::Cancelled));
    assert_eq!(sequence(&host), 1);
    assert_eq!(recovery::raw_cursor(&host, &provider), recovery::CURSOR);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn live_message(space: &str, id: &str, revision: i64, text: &str) -> Value {
    let address = json!([[null, null, null, [null, "thread", [[space]]]], id]);
    json!([[[{"7":[revision],"8":[[{"12":6,"6":[[{
        "1":address,"2":[["peer"]],"3":"1790000000123456","10":text
    }]]}]]}]]])
}

fn read_messages(
    events: &crate::service_wire::host::LiveEventStream,
    messages: &mut Vec<(String, bool)>,
) {
    while let LiveEventPoll::Frame(frame) = events.try_next() {
        let page = EventPage::decode(&frame).unwrap();
        for event in page.events {
            let body: Value = serde_json::from_str(event.event.get()).unwrap();
            if let Some(id) = body["message"]["id"].as_str() {
                messages.push((id.into(), event.is_live_arrival));
            }
        }
    }
}

fn seed_cache(host: &RefCell<ControlHost>, provider: &ProviderHandle) {
    host.borrow_mut().commit_provider(provider, &ProviderDelivery {
        id: "local-cache", events: &[
            br#"{"type":"selfIdentified","member":{"id":"self","kind":"human","displayName":"Cached profile"}}"#,
            br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space","title":"Local title"},{"id":"space/hidden","kind":"space"},{"id":"space/cached-only","kind":"space"}]}"#,
        ], previous_checkpoint: None, checkpoint: None, is_live: false,
    }, now()).unwrap();
}

fn session<'a>(
    host: &'a RefCell<ControlHost>,
    provider: &'a ProviderHandle,
) -> GoogleLiveSession<'a> {
    GoogleLiveSession {
        host,
        provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    }
}

fn respond(listener: &TcpListener, method: &str, auth: &str, request: &[u8], response: &[u8]) {
    let (mut socket, received) = next_rpc_with_body(listener, method, auth);
    assert_eq!(received, request);
    reply(socket.get_mut(), response, "");
}

fn stopped() -> Result<Exit, GoogleStartupError> {
    Ok(Exit::Terminated(Termination::Channel(
        Failure::ServerStopped,
    )))
}

fn next_page(stream: &crate::service_wire::host::LiveEventStream) -> Vec<Value> {
    let LiveEventPoll::Frame(frame) = stream.try_next() else {
        panic!("startup page did not publish");
    };
    EventPage::decode(&frame)
        .unwrap()
        .events
        .into_iter()
        .map(|event| serde_json::from_str(event.event.get()).unwrap())
        .collect()
}

fn identity(id: &str) -> Vec<u8> {
    let mut user_id = Vec::new();
    part(&mut user_id, 1, id.as_bytes());
    let mut status = Vec::new();
    part(&mut status, 1, &user_id);
    let mut response = Vec::new();
    part(&mut response, 1, &status);
    response
}

fn directory_page(user: u64, items: &[Vec<u8>]) -> Vec<u8> {
    let mut revision = Vec::new();
    number(&mut revision, 1, user);
    let mut output = Vec::new();
    part(&mut output, 3, &revision);
    for item in items {
        part(&mut output, 4, item);
    }
    output
}

fn world_item(id: &str, revision: u64, blocked: bool) -> Vec<u8> {
    world_item_with_mark(id, revision, blocked, None)
}

fn world_item_with_mark(id: &str, revision: u64, blocked: bool, mark: Option<u64>) -> Vec<u8> {
    let mut space = Vec::new();
    part(&mut space, 1, id.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &space);
    let mut revision_stamp = Vec::new();
    number(&mut revision_stamp, 1, revision);
    let mut read = Vec::new();
    number(&mut read, 2, 1_790_000_000_111_111);
    number(&mut read, 29, 1_790_000_000_112_222);
    part(&mut read, 12, &[16, 3, 16, 78]);
    if blocked {
        number(&mut read, 15, 1);
    }
    if let Some(mark) = mark {
        number(&mut read, 18, mark);
    }
    let mut item = Vec::new();
    part(&mut item, 1, &group);
    part(&mut item, 2, &revision_stamp);
    part(&mut item, 4, &read);
    number(&mut item, 19, 5);
    number(&mut item, 27, 1);
    item
}
