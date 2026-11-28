use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_history::{message, topic, wait_ready},
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::{
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::{ColumnValue, MediaProjection, ProjectionQuery},
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const GROUP: &[u8] = &[10, 5, 10, 3, b'o', b'n', b'e'];
const TOKEN: &[u8] = br#"{"id":"pin-token","type":"attachment"}"#;
const CREATED: u64 = 1_790_000_000_123_456;

#[tokio::test]
async fn message_pins_commit_fresh_media_and_replay_confirmed_mutations() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (read_started, read_held) = oneshot::channel();
    let (resume_read, release_read) = mpsc::channel();
    let (write_started, held) = oneshot::channel();
    let (resume, release) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        // An explicit false overrides the legacy capability list.
        permission(&listener, false);
        let mut pending = list_rpc(&listener);
        let activity = frame(&json!([[
            2,
            live_message("one", "ordinary", 31, "An ordinary arrival")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", activity.len()).unwrap();
        poll.get_mut().write_all(&activity).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        read_started.send(()).unwrap();
        release_read.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(pending.get_mut(), &pin_page(true), "");
        permission(&listener, false);

        permission(&listener, true);
        target(&listener);
        let mut apply = label(&listener, true);
        write_started.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(apply.get_mut(), &[], "");
        permission(&listener, true);
        list(&listener, true);

        permission(&listener, true);
        target(&listener);
        let mut remove = label(&listener, false);
        reply(remove.get_mut(), &[], "");
        permission(&listener, true);
        list(&listener, false);

        permission(&listener, true);
        target(&listener);
        let mut ambiguous = label(&listener, true);
        reply(ambiguous.get_mut(), &[], "");
        permission(&listener, true);
        list(&listener, false);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        let pending_read = read(&owner);
        read_held.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .any(|event| event["message"]["id"] == "ordinary")
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        resume_read.send(()).unwrap();
        let initial = successful(receive(pending_read).await);
        assert_eq!(initial["messages"][0]["id"], "pin");
        assert_eq!(initial["members"][0]["id"], "peer");
        assert_eq!(initial["canModify"], false);
        assert_eq!(cached(&directory), initial);
        assert_eq!(visible_sources(&directory, 0.), 1);
        assert_eq!(visible_sources(&directory, 901.), 0);
        assert_failure(
            receive(change(&owner, "refused", false)).await,
            "notAuthorized",
        );

        let pending = change(&owner, "apply", true);
        held.await.unwrap();
        assert_eq!(operation(&owner, "apply").await["state"], "dispatching");
        assert_eq!(cached(&directory), initial);
        resume.send(()).unwrap();
        let applied = successful(receive(pending).await);
        assert_eq!(applied["canModify"], true);
        assert_eq!(cached(&directory)["canModify"], false);
        assert_eq!(operation(&owner, "apply").await["result"], applied);
        assert_eq!(
            successful(receive(change(&owner, "apply", true)).await),
            applied
        );
        assert_failure(
            receive(change(&owner, "apply", false)).await,
            "operationConflict",
        );

        let removed = successful(receive(change(&owner, "remove", false)).await);
        assert_eq!(removed["messages"], json!([]));
        assert_eq!(cached(&directory)["messages"], json!([]));
        assert_eq!(visible_sources(&directory, 0.), 0);

        assert_failure(
            receive(change(&owner, "ambiguous", true)).await,
            "operationUnknown",
        );
        assert_eq!(operation(&owner, "ambiguous").await["state"], "unknown");
        assert_failure(
            receive(change(&owner, "ambiguous", true)).await,
            "operationUnknown",
        );
        collect(&stream, &mut events);
        let pins: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "messagePinsLoaded")
            .collect();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0]["pins"], initial);
        assert_eq!(pins[1]["pins"]["messages"], json!([]));
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn read(owner: &EmbeddedHost) -> PendingRequest {
    submit_control(
        owner,
        "read-pins",
        "getMessagePins",
        json!({"conversationID":"space/one"}),
        context("session"),
    )
}

fn change(owner: &EmbeddedHost, operation: &str, pinned: bool) -> PendingRequest {
    submit_control(
        owner,
        operation,
        "setMessagePinned",
        json!({
            "operationID":operation,"pinned":pinned,"address":{"conversation":"space/one","thread":"thread","message":"pin"}
        }),
        context("session"),
    )
}

async fn operation(owner: &EmbeddedHost, id: &str) -> Value {
    successful(
        receive(submit_control(
            owner,
            "receipt",
            "getOperation",
            json!({"operationID":id}),
            context("session"),
        ))
        .await,
    )
}

fn permission(listener: &TcpListener, allowed: bool) {
    let (mut details, request) = next_rpc_with_body(listener, "get_group", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, GROUP);
    for option in [0, 1, 5, 7, 8, 9] {
        number(&mut expected, 4, option);
    }
    number(&mut expected, 5, 1);
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    let mut group = Vec::new();
    part(&mut group, 1, GROUP);
    let mut answer = Vec::new();
    part(&mut answer, 1, &group);
    number(&mut answer, 6, 2);
    reply(details.get_mut(), &answer, "");

    let (mut permissions, request) =
        next_rpc_with_body(listener, "get_group_scoped_capabilities", AUTH);
    let mut user = Vec::new();
    part(&mut user, 1, b"self");
    let mut member = Vec::new();
    part(&mut member, 1, &user);
    let mut membership = Vec::new();
    part(&mut membership, 1, &member);
    part(&mut membership, 3, GROUP);
    let mut expected = Vec::new();
    part(&mut expected, 1, &membership);
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    let mut capability = Vec::new();
    part(&mut capability, 1, &membership);
    number(&mut capability, 2, 59);
    let mut explicit = Vec::new();
    number(&mut explicit, 59, u64::from(allowed));
    part(&mut capability, 3, &explicit);
    let mut answer = Vec::new();
    part(&mut answer, 1, &capability);
    reply(permissions.get_mut(), &answer, "");
}

pub(super) fn address() -> Vec<u8> {
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic("one", "thread"));
    let mut address = Vec::new();
    part(&mut address, 1, &parent);
    part(&mut address, 2, b"pin");
    address
}

fn list(listener: &TcpListener, contains_pin: bool) {
    reply(list_rpc(listener).get_mut(), &pin_page(contains_pin), "");
}

fn list_rpc(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, request) = next_rpc_with_body(listener, "list_messages", AUTH);
    let mut expected = Vec::new();
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic("one", ""));
    part(&mut expected, 1, &parent);
    number(&mut expected, 2, 100);
    let mut filter = Vec::new();
    part(&mut filter, 8, &[8, 2]);
    number(&mut filter, 9, u64::MAX);
    part(&mut expected, 4, &filter);
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    socket
}

fn pin_page(contains_pin: bool) -> Vec<u8> {
    let mut answer = Vec::new();
    if contains_pin {
        part(&mut answer, 1, &pinned_message());
    }
    answer
}

fn target(listener: &TcpListener) {
    let (mut socket, request) = next_rpc_with_body(listener, "get_message", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, &address());
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    let mut answer = Vec::new();
    part(&mut answer, 1, &pinned_message());
    reply(socket.get_mut(), &answer, "");
}

fn label(listener: &TcpListener, apply: bool) -> BufReader<TcpStream> {
    let method = if apply {
        "apply_message_label"
    } else {
        "remove_message_label"
    };
    let (socket, request) = next_rpc_with_body(listener, method, AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, &address());
    part(&mut expected, 2, &[8, 2, 24, 0]);
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    socket
}

pub(super) fn pinned_message() -> Vec<u8> {
    let mut body = message("one", "thread", "pin", CREATED);
    let mut id = Vec::new();
    part(&mut id, 1, b"peer");
    let mut member = Vec::new();
    part(&mut member, 1, &id);
    part(&mut member, 2, b"Peer");
    part(&mut body, 2, &member);
    let mut attachment = Vec::new();
    part(&mut attachment, 1, b"pin-token");
    part(&mut attachment, 3, b"board.png");
    part(&mut attachment, 4, b"image/png");
    let mut annotation = Vec::new();
    part(&mut annotation, 10, &attachment);
    part(&mut body, 11, &annotation);
    number(&mut body, 28, 1);
    body
}

fn cached(directory: &Directory) -> Value {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut result = Value::Null;
            storage.read_projection(ProjectionQuery::Pins(b"space/one"), |mut row| {
                row.visit(|_, value| {
                    let ColumnValue::Text(body) = value else {
                        panic!("expected a pin snapshot");
                    };
                    result = serde_json::from_slice(body).unwrap();
                    Ok(())
                })
            })?;
            Ok(result)
        })
        .unwrap()
}

pub(super) fn visible_sources(directory: &Directory, offset: f64) -> usize {
    let at: DateTime<Utc> = std::time::SystemTime::now().into();
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut count = 0;
            storage.read_media(
                MediaProjection::VisibleSources {
                    key: TOKEN,
                    now: at.timestamp_millis() as f64 / 1000. + offset,
                },
                |_| {
                    count += 1;
                    Ok(())
                },
            )?;
            Ok(count)
        })
        .unwrap()
}
