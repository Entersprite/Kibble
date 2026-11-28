use super::{
    managed_activity::{ACTIVE, attach, forward},
    managed_commands::{assert_failure, context, receive, successful},
    managed_profiles::{direct_item, member},
    *,
};
use crate::service_wire::host::runtime::{
    EmbeddedHost, GoogleStart, PendingRequest, RequestContext,
};

const AUTH: &str = "AUTH=registered";

#[tokio::test]
async fn roster_pages_commit_joined_profiles_and_cancel_on_attachment_retirement() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let (page_started, held_page) = oneshot::channel();
    let (release, finish_page) = mpsc::channel();
    let (late_started, held_late) = oneshot::channel();
    let (verified_stop, stopped) = oneshot::channel();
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
        let mut ping = forward(&listener, "synthetic", AUTH, "0", "1", ACTIVE);
        reply(ping.get_mut(), &[], "");
        respond(
            &listener,
            "paginated_world",
            AUTH,
            WORLD_REQUEST,
            &directory_page(20, &[world_item("one", 30, false), direct_item()]),
        );
        opened.send(()).unwrap();

        let mut first = list(&listener, None);
        page_started.send(()).unwrap();
        let echo = frame(&json!([[
            2,
            live_message("one", "roster-echo", 31, "Live during member lookup")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", echo.len()).unwrap();
        poll.get_mut().write_all(&echo).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        finish_page.recv_timeout(Duration::from_secs(5)).unwrap();
        let rows = [
            registration(Some("first"), "one", 2, false),
            registration(Some("invited"), "one", 1, false),
            registration(None, "one", 2, false),
        ];
        reply(first.get_mut(), &page(&rows, Some("next")), "");

        let mut second = list(&listener, Some("next"));
        let rows = [
            registration(Some("second"), "one", 2, true),
            registration(Some("first"), "one", 2, true),
        ];
        reply(second.get_mut(), &page(&rows, None), "");
        let (mut socket, lookup) = next_rpc_with_body(&listener, "get_members", AUTH);
        assert_eq!(lookup, profile_request(&["first", "second"]));
        let mut profiles = Vec::new();
        part(&mut profiles, 1, &member("second", 0, "Second"));
        part(&mut profiles, 1, &member("foreign", 0, "Unrequested"));
        part(&mut profiles, 1, &member("first", 0, "First"));
        reply(socket.get_mut(), &profiles, "");

        let mut foreign = list(&listener, None);
        reply(
            foreign.get_mut(),
            &page(
                &[registration(Some("foreign"), "wrong-space", 2, true)],
                None,
            ),
            "",
        );
        let mut late = list(&listener, None);
        late_started.send(()).unwrap();
        assert_eq!(
            late.read(&mut [0]).unwrap(),
            0,
            "detaching must cancel the held roster request"
        );
        verified_stop.send(()).unwrap();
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
    time::timeout(Duration::from_secs(13), async {
        ready.await.unwrap();
        let stream = owner
            .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let lease = attach(&owner, "session", "1").await;
        let unauthorized = RequestContext {
            grants: Vec::new(),
            ..context("session")
        };
        assert_failure(
            receive(load(
                &owner,
                "other-account",
                &lease,
                "space/one",
                unauthorized,
            ))
            .await,
            "notAuthorized",
        );
        assert_failure(
            receive(load(
                &owner,
                "other-session",
                &lease,
                "space/one",
                context("other"),
            ))
            .await,
            "clientAttachmentExpired",
        );
        assert_failure(
            receive(load(
                &owner,
                "unknown",
                &lease,
                "space/unknown",
                context("session"),
            ))
            .await,
            "invalidRequest",
        );
        successful(
            receive(load(
                &owner,
                "direct",
                &lease,
                "dm/pair",
                context("session"),
            ))
            .await,
        );
        let first = load(&owner, "first", &lease, "space/one", context("session"));
        held_page.await.unwrap();
        assert_failure(
            receive(load(
                &owner,
                "overlap",
                &lease,
                "space/one",
                context("session"),
            ))
            .await,
            "overloaded",
        );
        let mut live = Vec::new();
        while live.is_empty() {
            read_messages(&stream, &mut live);
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(live, [("roster-echo".into(), true)]);
        release.send(()).unwrap();
        successful(receive(first).await);
        assert_failure(
            receive(load(
                &owner,
                "foreign-row",
                &lease,
                "space/one",
                context("session"),
            ))
            .await,
            "providerFailure",
        );
        let pending = load(&owner, "late", &lease, "space/one", context("session"));
        held_late.await.unwrap();
        successful(
            receive(submit_control(
                &owner,
                "detach",
                "detachAccountClient",
                json!({"attachmentID":lease}),
                context("session"),
            ))
            .await,
        );
        assert_failure(receive(pending).await, "clientAttachmentExpired");
        stopped.await.unwrap();

        let mut roster_events = Vec::new();
        while let LiveEventPoll::Frame(frame) = stream.try_next() {
            for event in EventPage::decode(&frame).unwrap().events {
                let event: Value = serde_json::from_str(event.event.get()).unwrap();
                if event["type"] == "membersChanged" {
                    assert_eq!(event["conversationID"], "space/one");
                    roster_events.push(event["members"].clone());
                }
            }
        }
        assert_eq!(
            roster_events,
            [json!([
                {"id":"first","kind":"human","displayName":"First"},
                {"id":"second","kind":"human","displayName":"Second"}
            ])]
        );
        let snapshot = owner
            .control(|host| host.event_page(EVENTS, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let snapshot = EventPage::decode(&snapshot).unwrap().snapshot.unwrap();
        let snapshot: Vec<Value> = serde_json::from_str(snapshot.get()).unwrap();
        let rows = snapshot
            .iter()
            .find(|event| event["type"] == "conversationsChanged")
            .unwrap();
        let row = rows["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "space/one")
            .unwrap();
        assert_eq!(row["members"], json!(["first", "second"]));
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn load(
    owner: &EmbeddedHost,
    id: &str,
    lease: &str,
    conversation: &str,
    session: RequestContext,
) -> PendingRequest {
    submit_control(
        owner,
        id,
        "sendHint",
        json!({
            "command":{"type":"loadMembers","conversationID":conversation},
            "attachmentID":lease,"sequence":"1"
        }),
        session,
    )
}

fn space_id(space: &str) -> Vec<u8> {
    let mut space_id = Vec::new();
    part(&mut space_id, 1, space.as_bytes());
    space_id
}

fn group_id(space: &str) -> Vec<u8> {
    let mut group = Vec::new();
    part(&mut group, 1, &space_id(space));
    group
}

fn list(listener: &TcpListener, token: Option<&str>) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "list_members", AUTH);
    let mut expected = Vec::new();
    number(&mut expected, 2, 4);
    number(&mut expected, 2, 5);
    if let Some(token) = token {
        part(&mut expected, 4, token.as_bytes());
    }
    part(&mut expected, 5, &group_id("one"));
    number(&mut expected, 7, 1);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

fn registration(user: Option<&str>, space: &str, state: u64, typed_group: bool) -> Vec<u8> {
    let mut id = Vec::new();
    if let Some(user) = user {
        let mut user_id = Vec::new();
        part(&mut user_id, 1, user.as_bytes());
        let mut member_id = Vec::new();
        part(&mut member_id, 1, &user_id);
        part(&mut id, 1, &member_id);
    }
    if typed_group {
        part(&mut id, 3, &group_id(space));
    } else {
        part(&mut id, 2, &space_id(space));
    }
    let mut membership = Vec::new();
    part(&mut membership, 1, &id);
    number(&mut membership, 3, state);
    membership
}

fn page(rows: &[Vec<u8>], next: Option<&str>) -> Vec<u8> {
    let mut page = Vec::new();
    for row in rows {
        part(&mut page, 1, row);
    }
    if let Some(next) = next {
        part(&mut page, 3, next.as_bytes());
    }
    page
}

fn profile_request(ids: &[&str]) -> Vec<u8> {
    let mut request = Vec::new();
    for id in ids {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        let mut member = Vec::new();
        part(&mut member, 1, &user);
        part(&mut request, 1, &member);
    }
    part(&mut request, 100, &[16, 3, 24, 138, 205, 255, 142, 131, 71]);
    request
}
