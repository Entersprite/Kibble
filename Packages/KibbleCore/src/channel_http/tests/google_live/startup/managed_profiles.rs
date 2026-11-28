use super::{
    managed_activity::{ACTIVE, forward},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, GoogleStart};

#[tokio::test]
async fn native_profiles_resolve_committed_senders_and_directory_members_without_blocking_live() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (profiles_started, waiting) = oneshot::channel();
    let (send_live, load_live) = mpsc::channel();
    let (finish_profiles, release_profiles) = mpsc::channel();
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
        poll.get_mut().write_all(b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        let mut initial = forward(&listener, "synthetic", "AUTH=registered", "0", "1", ACTIVE);
        reply(initial.get_mut(), &[], "");
        let directory = directory_page(20, &[direct_item(), world_item("one", 30, false)]);
        respond(
            &listener,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory,
        );

        let mut first = members_request(&listener, &["bot", "self"]);
        profiles_started.send(()).unwrap();
        load_live.recv_timeout(Duration::from_secs(5)).unwrap();
        let message = frame(&json!([[
            1,
            live_message("one", "while-profiles", 31, "Live message")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", message.len()).unwrap();
        poll.get_mut().write_all(&message).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        release_profiles
            .recv_timeout(Duration::from_secs(5))
            .unwrap();

        let mut members = Vec::new();
        part(&mut members, 1, &member("bot", 1, "Helper"));
        part(&mut members, 1, &member("self", 0, "Signed in"));
        part(&mut members, 1, &member("foreign", 0, "Unrequested"));
        reply(first.get_mut(), &members, "");

        let mut failure = members_request(&listener, &["peer"]);
        failure
            .get_mut()
            .write_all(
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut retry = members_request(&listener, &["peer"]);
        let mut wrapped = Vec::new();
        part(&mut wrapped, 2, &member("peer", 0, "Peer from message"));
        let mut result = Vec::new();
        part(&mut result, 2, &wrapped);
        reply(retry.get_mut(), &result, "");
        loop {
            let (mut socket, rpc) = accept(&listener);
            let ids = read_presence(&mut socket, &rpc);
            return_presence(&mut socket, &ids);
            if ids.iter().any(|id| id == "peer") {
                break;
            }
        }
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback_with_profiles(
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
    time::timeout(Duration::from_secs(11), async {
        waiting.await.unwrap();
        let stream = owner
            .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        send_live.send(()).unwrap();
        let mut live = Vec::new();
        while live.is_empty() {
            read_messages(&stream, &mut live);
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(live, [("while-profiles".into(), true)]);
        finish_profiles.send(()).unwrap();

        let mut events = Vec::<Value>::new();
        loop {
            if let LiveEventPoll::Frame(frame) = stream.try_next() {
                events.extend(
                    EventPage::decode(&frame)
                        .unwrap()
                        .events
                        .iter()
                        .map(|event| serde_json::from_str(event.event.get()).unwrap()),
                );
                if events
                    .iter()
                    .any(|event| event["type"] == "presenceChanged" && event["member"] == "peer")
                {
                    break;
                }
            } else {
                time::sleep(Duration::from_millis(5)).await;
            }
        }
        let names: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "membersResolved")
            .flat_map(|event| event["members"].as_array().unwrap())
            .map(|member| {
                (
                    member["id"].as_str().unwrap(),
                    member["displayName"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("bot", "Helper"),
                ("self", "Signed in"),
                ("peer", "Peer from message")
            ]
        );
        let phases: Vec<_> = events
            .iter()
            .filter_map(|event| {
                let status = &event["syncStatus"];
                (status["resource"] == "profiles").then(|| status["phase"].as_str().unwrap())
            })
            .collect();
        assert_eq!(phases, ["failed", "ready"]);
        let classified = events
            .iter()
            .find(|event| event["type"] == "conversationClassified")
            .unwrap();
        assert_eq!(classified["conversation"]["kind"], "appDirectMessage");
        let snapshot = owner
            .control(|host| host.event_page(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let driver = EventPage::decode(&snapshot).unwrap().snapshot.unwrap();
        let rows: Vec<Value> = serde_json::from_str(driver.get()).unwrap();
        let conversations = rows
            .iter()
            .find(|row| row["type"] == "conversationsChanged")
            .unwrap();
        let bot = conversations["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "dm/pair")
            .unwrap();
        assert_eq!(bot["members"], json!(["self", "bot"]));
        assert_eq!(bot["kind"], "appDirectMessage");
        assert_eq!(bot["readPosition"], "2026-09-21T14:13:20.123456Z");
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) fn direct_item() -> Vec<u8> {
    let mut dm = Vec::new();
    part(&mut dm, 1, b"pair");
    let mut group = Vec::new();
    part(&mut group, 3, &dm);
    let mut membership = Vec::new();
    for id in ["self", "bot"] {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        part(&mut membership, 1, &user);
    }
    let mut read = Vec::new();
    number(&mut read, 2, 1_790_000_000_123_456);
    let mut item = Vec::new();
    part(&mut item, 1, &group);
    part(&mut item, 2, &[8, 7]);
    part(&mut item, 4, &read);
    part(&mut item, 6, &membership);
    number(&mut item, 19, 1);
    item
}

pub(super) fn member(id: &str, kind: u64, name: &str) -> Vec<u8> {
    let mut identity = Vec::new();
    part(&mut identity, 1, id.as_bytes());
    number(&mut identity, 2, kind);
    let mut user = Vec::new();
    part(&mut user, 1, &identity);
    part(&mut user, 2, name.as_bytes());
    let mut member = Vec::new();
    part(&mut member, 1, &user);
    member
}

fn members_request(listener: &TcpListener, ids: &[&str]) -> BufReader<TcpStream> {
    loop {
        let (mut socket, rpc) = accept(listener);
        if rpc.target.starts_with("/u/2/api/get_user_presence?") {
            let selected = read_presence(&mut socket, &rpc);
            assert!(selected.iter().all(|id| id == "self"));
            return_presence(&mut socket, &selected);
            continue;
        }
        assert!(rpc.target.starts_with("/u/2/api/get_members?"));
        let mut expected = Vec::new();
        for id in ids {
            let mut user = Vec::new();
            part(&mut user, 1, id.as_bytes());
            let mut member = Vec::new();
            part(&mut member, 1, &user);
            part(&mut expected, 1, &member);
        }
        part(
            &mut expected,
            100,
            &[16, 3, 24, 138, 205, 255, 142, 131, 71],
        );
        assert_eq!(rpc_body(&mut socket, &rpc), expected);
        return socket;
    }
}

fn read_presence(socket: &mut BufReader<TcpStream>, rpc: &Request) -> Vec<String> {
    use crate::protobuf::read_field;
    assert!(rpc.target.starts_with("/u/2/api/get_user_presence?"));
    let bytes = rpc_body(socket, rpc);
    let mut input = bytes.as_slice();
    let mut selected = Vec::new();
    while let Some(field) = read_field(input) {
        if field.number == 1 {
            let user = &input[field.payload_start..field.end];
            let identity = read_field(user).unwrap();
            selected.push(
                String::from_utf8(user[identity.payload_start..identity.end].to_vec()).unwrap(),
            );
        }
        input = &input[field.end..];
    }
    selected
}

fn rpc_body(socket: &mut BufReader<TcpStream>, rpc: &Request) -> Vec<u8> {
    assert_eq!(rpc.method, "POST");
    assert_eq!(
        rpc.header("cookie"),
        "COMPASS=old; AUTH=registered; COMPASS=new"
    );
    assert_eq!(rpc.header("x-framework-xsrf-token"), "test");
    let mut body = vec![0; rpc.header("content-length").parse().unwrap()];
    socket.read_exact(&mut body).unwrap();
    body
}

fn return_presence(socket: &mut BufReader<TcpStream>, selected: &[String]) {
    let mut response = Vec::new();
    for id in selected {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        let mut presence = Vec::new();
        part(&mut presence, 1, &user);
        number(&mut presence, 2, 1);
        part(&mut response, 1, &presence);
    }
    reply(socket.get_mut(), &response, "");
}
