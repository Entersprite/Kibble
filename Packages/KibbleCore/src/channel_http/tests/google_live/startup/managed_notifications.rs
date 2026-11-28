use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_direct_opening::dm,
    managed_directory::ready,
    managed_management::group,
    managed_own_status::{boot, bootstrap, collect, live},
    managed_profiles::direct_item,
    *,
};
use crate::{
    service_wire::{
        ReplyResult,
        host::{
            LiveEventStream,
            runtime::{EmbeddedHost, PendingRequest},
        },
    },
    storage::{ColumnValue, ProjectionQuery},
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];

#[tokio::test]
async fn notification_writes_preserve_opaque_settings_and_commit_addressed_readback() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let started: DateTime<Utc> = std::time::SystemTime::now().into();
    let expiry = started.timestamp() + 3600;
    let server = thread::spawn(move || {
        let mut poll = boot(
            &listener,
            false,
            &[world_item("one", 30, false), direct_item()],
        );
        let room = group("one");
        let existing = opaque_settings(1, None);
        let timed = opaque_settings(2, Some((expiry as u64, 375_000_000)));
        reply_group(&listener, &room, &room, 4, 2, &existing);
        update(&listener, &room, &timed, &[]);
        reply_group(&listener, &room, &room, 4, 2, &timed);

        reply_group(&listener, &room, &room, 4, 2, &timed);
        update(&listener, &room, &existing, &[]);
        reply_group(&listener, &room, &room, 4, 2, &existing);

        reply_group(&listener, &room, &room, 4, 2, &timed);
        let never = settings(3, 1);
        update(&listener, &room, &never, &[]);
        reply_group(&listener, &room, &room, 4, 2, &never);

        let direct = dm("pair");
        let direct_before = settings(4, 1);
        let direct_after = settings(4, 2);
        reply_group(&listener, &direct, &direct, 1, 2, &direct_before);
        update(&listener, &direct, &direct_after, &[]);
        reply_group(&listener, &direct, &direct, 1, 2, &direct_after);

        reply_group(&listener, &room, &room, 4, 2, &never);
        let less = settings(2, 1);
        let mut acknowledged = Vec::new();
        part(&mut acknowledged, 1, &less);
        update(&listener, &room, &less, &acknowledged);
        reply_group(&listener, &room, &group("unrelated"), 4, 2, &less);

        reply_group(&listener, &room, &room, 4, 1, &never);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(18), async {
        let status = ready(&owner).await;
        assert_eq!(status["capabilities"]["canSetNotificationLevel"], true);
        assert!(
            status["capabilities"]["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("conversationMute"))
        );
        let client_date = DateTime::from_timestamp(expiry, 375_300_000)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let rounded = DateTime::from_timestamp(expiry, 375_000_000).unwrap();
        let expected = rounded.timestamp_millis() as f64 / 1000.0;
        let past = DateTime::from_timestamp(expiry - 7200, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let too_far = DateTime::from_timestamp(expiry + 121 * 86400, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        for invalid in [past, too_far] {
            assert_failure(
                receive(mute(
                    &owner,
                    "space/one",
                    json!({"type":"until","date":invalid}),
                ))
                .await,
                "providerFailure",
            );
        }
        assert_failure(
            receive(level(&owner, "dm/pair", "less")).await,
            "unsupportedOperation",
        );

        assert_eq!(
            successful(
                receive(mute(
                    &owner,
                    "space/one",
                    json!({"type":"until","date":client_date})
                ))
                .await
            ),
            json!({})
        );
        assert_eq!(
            projected(&directory, "space/one"),
            ("provider:77".into(), true, Some(expected))
        );
        successful(receive(mute(&owner, "space/one", json!({"type":"off"}))).await);
        assert_eq!(
            projected(&directory, "space/one"),
            ("provider:77".into(), false, None)
        );
        successful(receive(level(&owner, "space/one", "never")).await);
        assert_eq!(
            projected(&directory, "space/one"),
            ("never".into(), false, None)
        );

        successful(receive(mute(&owner, "dm/pair", json!({"type":"untilResumed"}))).await);
        assert_eq!(
            projected(&directory, "dm/pair"),
            ("always".into(), true, None)
        );

        assert_failure(
            receive(level(&owner, "space/one", "less")).await,
            "providerFailure",
        );
        assert_eq!(
            projected(&directory, "space/one"),
            ("never".into(), false, None)
        );
        assert_failure(
            receive(mute(&owner, "space/one", json!({"type":"untilResumed"}))).await,
            "unsupportedOperation",
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn notification_writes_accept_matching_echoes_and_fence_conflicting_updates() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (first, first_echo) = oneshot::channel();
    let (second, second_echo) = oneshot::channel();
    let (third, third_echo) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let room = group("one");
        let first_read = hold_group(&listener, &room);
        push(&mut poll, 2, 21, 2, Value::Null);
        first.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        answer_group(first_read, &room, 4, 2, &settings(4, 1));

        reply_group(&listener, &room, &room, 4, 2, &settings(2, 1));
        update(&listener, &room, &settings(2, 2), &[]);
        let matching = hold_group(&listener, &room);
        push(&mut poll, 3, 22, 2, json!([2]));
        second.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        answer_group(matching, &room, 4, 2, &settings(2, 2));

        reply_group(&listener, &room, &room, 4, 2, &settings(2, 2));
        update(&listener, &room, &settings(3, 1), &[]);
        let conflicting = hold_group(&listener, &room);
        push(&mut poll, 4, 23, 5, Value::Null);
        third.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        answer_group(conflicting, &room, 4, 2, &settings(3, 1));
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(18), async {
        ready(&owner).await;
        let stream = live(&owner);
        let first = mute(&owner, "space/one", json!({"type":"untilResumed"}));
        first_echo.await.unwrap();
        wait_for_echo(&stream, "less", None).await;
        release.send(()).unwrap();
        assert_failure(receive(first).await, "providerFailure");
        assert_eq!(projected(&directory, "space/one"), ("less".into(), false, None));

        let matching = mute(&owner, "space/one", json!({"type":"untilResumed"}));
        second_echo.await.unwrap();
        wait_for_echo(&stream, "less", Some(true)).await;
        release.send(()).unwrap();
        successful(receive(matching).await);
        assert_eq!(projected(&directory, "space/one"), ("less".into(), true, None));

        let conflicting = level(&owner, "space/one", "never");
        third_echo.await.unwrap();
        wait_for_echo(&stream, "lessWithNewThreads", None).await;
        release.send(()).unwrap();
        assert!(matches!(receive(conflicting).await,
            ReplyResult::Failure { code, details: Some(details) }
                if code == "providerFailure" && details["message"].as_str().unwrap().contains("did not confirm")));
        assert_eq!(projected(&directory, "space/one"), ("lessWithNewThreads".into(), true, None));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn level(owner: &EmbeddedHost, room: &str, level: &str) -> PendingRequest {
    submit_control(
        owner,
        "level",
        "setNotificationSetting",
        json!({"conversationID":room,"level":level}),
        context("session"),
    )
}

fn mute(owner: &EmbeddedHost, room: &str, pause: Value) -> PendingRequest {
    submit_control(
        owner,
        "mute",
        "setConversationMute",
        json!({"conversationID":room,"pause":pause}),
        context("session"),
    )
}

fn hold_group(listener: &TcpListener, target: &[u8]) -> TcpStream {
    let (socket, request) = next_rpc_with_body(listener, "get_group", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, target);
    for option in [0, 1, 5, 7, 8, 9] {
        number(&mut expected, 4, option);
    }
    number(&mut expected, 5, 1);
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    socket.into_inner()
}

fn reply_group(
    listener: &TcpListener,
    target: &[u8],
    returned: &[u8],
    kind: u64,
    state: u64,
    settings: &[u8],
) {
    answer_group(
        hold_group(listener, target),
        returned,
        kind,
        state,
        settings,
    );
}

fn answer_group(mut socket: TcpStream, target: &[u8], kind: u64, state: u64, settings: &[u8]) {
    let mut address = Vec::new();
    part(&mut address, 1, &[10, 4, b's', b'e', b'l', b'f']);
    part(&mut address, 2, target);
    let mut read = Vec::new();
    part(&mut read, 1, &address);
    part(&mut read, 12, settings);
    let mut group = Vec::new();
    part(&mut group, 1, target);
    part(&mut group, 12, &read);
    number(&mut group, 33, kind);
    let mut response = Vec::new();
    part(&mut response, 1, &group);
    number(&mut response, 6, state);
    reply(&mut socket, &response, "");
}

fn update(listener: &TcpListener, target: &[u8], settings: &[u8], response: &[u8]) {
    let mut request = Vec::new();
    part(&mut request, 1, target);
    part(&mut request, 2, settings);
    part(&mut request, 100, HEADER);
    respond(
        listener,
        "update_group_notification_settings",
        AUTH,
        &request,
        response,
    );
}

fn settings(level: u64, mute: u64) -> Vec<u8> {
    let mut level_wire = Vec::new();
    number(&mut level_wire, 2, level);
    part(&mut level_wire, 3, &mute_settings(mute, None));
    level_wire
}

fn opaque_settings(mute: u64, expiry: Option<(u64, u64)>) -> Vec<u8> {
    let mut current = Vec::new();
    number(&mut current, 1, 2);
    number(&mut current, 2, 4);
    number(&mut current, 2, 77);
    part(&mut current, 39, b"future settings");
    part(&mut current, 3, &mute_settings(mute, expiry));
    current
}

fn mute_settings(state: u64, expiry: Option<(u64, u64)>) -> Vec<u8> {
    let mut mute = Vec::new();
    number(&mut mute, 1, state);
    if let Some((seconds, nanos)) = expiry {
        let mut time = Vec::new();
        number(&mut time, 1, seconds);
        number(&mut time, 2, nanos);
        part(&mut mute, 2, &time);
    }
    mute
}

fn projected(directory: &Directory, id: &str) -> (std::string::String, bool, Option<f64>) {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut level = None;
            let mut muted = false;
            let mut expiry = None;
            storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |mut row| {
                row.visit(|name, value| {
                    match (name, value) {
                        (b"notificationLevel", ColumnValue::Text(raw)) => {
                            level = Some(std::str::from_utf8(raw).unwrap().into())
                        }
                        (b"isMuted", ColumnValue::Integer(value)) => muted = value != 0,
                        (b"notificationMuteUntil", ColumnValue::Real(at)) => expiry = Some(at),
                        _ => {}
                    }
                    Ok(())
                })
            })?;
            Ok((level.expect("conversation exists"), muted, expiry))
        })
        .unwrap()
}

fn push(poll: &mut BufReader<TcpStream>, aid: u32, revision: i64, level: i64, mute: Value) {
    let body = json!([[[{"6":[revision],"8":[[
        {"12":18,"17":[[["one"]],[null,level,mute]]}
    ]]}]]]);
    let bytes = frame(&json!([[aid, body]]));
    write!(poll.get_mut(), "{:x}\r\n", bytes.len()).unwrap();
    poll.get_mut().write_all(&bytes).unwrap();
    poll.get_mut().write_all(b"\r\n").unwrap();
}

async fn wait_for_echo(stream: &LiveEventStream, level: &str, muted: Option<bool>) {
    let mut events = Vec::new();
    loop {
        collect(stream, &mut events);
        if events.iter().any(|event| {
            event["type"] == "conversationNotificationSettingsChanged"
                && event["conversationID"] == "space/one"
                && event["notificationLevel"] == level
                && event["muted"].as_bool() == muted
        }) {
            return;
        }
        time::sleep(Duration::from_millis(5)).await;
    }
}
