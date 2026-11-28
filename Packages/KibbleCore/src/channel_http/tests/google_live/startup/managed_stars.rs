use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_history::wait_ready,
    managed_own_status::{boot, bootstrap, collect, live},
    managed_pins::{address, pinned_message, visible_sources},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const FILTER: &[u8] = b"\x0a\x19\x08\x03\x12\x15\x2a\x13\x08\x02\x12\x07\x42\x05label\x1a\x06\x42\x04\x31\x30\x30\x47";
const CURSOR: &str = "opaque+cursor/1";

#[tokio::test]
async fn starred_pages_fence_live_changes_and_personal_labels_require_addressed_confirmation() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (page_started, held) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let (proof_started, proof_held) = oneshot::channel();
    let (continue_proof, release_proof) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut stale = list_rpc(&listener, None);
        send(&mut poll, 2, change_event(21, 69, 1));
        page_started.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(stale.get_mut(), &page(&[star_message(1)], None), "");

        let mut current = list_rpc(&listener, None);
        reply(
            current.get_mut(),
            &page(&[star_message(1), star_message(2)], Some(CURSOR)),
            "",
        );
        let mut empty = list_rpc(&listener, Some(CURSOR));
        reply(empty.get_mut(), &page(&[], Some("advance")), "");
        let mut repeated = list_rpc(&listener, Some("advance"));
        reply(repeated.get_mut(), &page(&[], Some("advance")), "");
        let mut missing = list_rpc(&listener, None);
        reply(missing.get_mut(), &[24, 1], "");

        message_rpc(&listener, false);
        label_rpc(&listener, true);
        message_rpc(&listener, true);
        message_rpc(&listener, true);
        label_rpc(&listener, false);
        message_rpc(&listener, false);
        message_rpc(&listener, false);
        label_rpc(&listener, true);
        message_rpc(&listener, false);
        send(&mut poll, 3, change_event(22, 68, 2));
        message_rpc(&listener, false);
        label_rpc(&listener, true);
        let mut proof = message_rpc_request(&listener);
        send(&mut poll, 4, change_event(23, 69, 1));
        proof_started.send(()).unwrap();
        release_proof.recv_timeout(Duration::from_secs(5)).unwrap();
        message_reply(&mut proof, true);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        assert_failure(
            receive(read(&owner, "invalid", Some(""))).await,
            "invalidRequest",
        );
        let pending = read(&owner, "start", None);
        held.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .any(|event| event["type"] == "messageStarChanged")
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        release.send(()).unwrap();
        let first = successful(receive(pending).await);
        assert_eq!(first["messages"].as_array().unwrap().len(), 1);
        assert_eq!(first["messages"][0]["id"], "pin");
        assert_eq!(first["members"][0]["id"], "peer");
        assert_eq!(first["nextCursor"], CURSOR);
        assert_eq!(visible_sources(&directory, 0.0), 1);
        let empty = successful(receive(read(&owner, "next", Some(CURSOR))).await);
        assert_eq!(empty["messages"], json!([]));
        assert_eq!(empty["nextCursor"], "advance");
        assert_failure(
            receive(read(&owner, "repeat", Some("advance"))).await,
            "providerFailure",
        );
        assert_failure(
            receive(read(&owner, "missing", None)).await,
            "providerFailure",
        );

        for (id, desired) in [("on", true), ("off", false)] {
            assert_eq!(
                successful(receive(write(&owner, id, desired)).await),
                json!({})
            );
            assert_eq!(
                successful(receive(write(&owner, id, desired)).await),
                json!({})
            );
            assert_failure(
                receive(write(&owner, id, !desired)).await,
                "operationConflict",
            );
        }
        assert_failure(
            receive(write(&owner, "unknown", true)).await,
            "operationUnknown",
        );
        assert_failure(
            receive(write(&owner, "unknown", true)).await,
            "operationUnknown",
        );
        let racing = write(&owner, "racing", true);
        proof_held.await.unwrap();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .filter(|event| event["type"] == "messageStarChanged")
                .count()
                == 4
                && events
                    .iter()
                    .any(|event| event["type"] == "messagePinsChanged")
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        continue_proof.send(()).unwrap();
        assert_failure(receive(racing).await, "operationUnknown");
        collect(&stream, &mut events);
        let changes: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "messageStarChanged")
            .collect();
        assert_eq!(changes.len(), 4);
        for (change, starred) in changes.into_iter().zip([false, true, false, false]) {
            assert_eq!(
                change["address"],
                json!({"conversation":"space/one","thread":"thread","message":"pin"})
            );
            assert_eq!(change["starred"], starred);
        }
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn read(owner: &EmbeddedHost, id: &str, cursor: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        id,
        "getStarredMessages",
        json!({"cursor":cursor}),
        context("session"),
    )
}

fn write(owner: &EmbeddedHost, id: &str, starred: bool) -> PendingRequest {
    submit_control(
        owner,
        id,
        "setMessageStarred",
        json!({
            "operationID":id,"starred":starred,
            "address":{"conversation":"space/one","thread":"thread","message":"pin"}
        }),
        context("session"),
    )
}

fn list_rpc(listener: &TcpListener, cursor: Option<&str>) -> BufReader<TcpStream> {
    let (socket, actual) = next_rpc_with_body(listener, "paginated_world", AUTH);
    let mut section = Vec::new();
    number(&mut section, 1, 30);
    part(&mut section, 10, &[10, 4, 8, 1, 16, 1, 18, 2, 8, 1]);
    let mut sort = vec![8, 4];
    if let Some(cursor) = cursor {
        part(&mut sort, 2, cursor.as_bytes());
    }
    part(&mut section, 11, &sort);
    part(&mut section, 16, FILTER);
    let mut expected = Vec::new();
    part(&mut expected, 1, HEADER);
    part(&mut expected, 2, &section);
    for option in [4, 2, 5, 6, 7, 3] {
        number(&mut expected, 4, option);
    }
    number(&mut expected, 9, 0);
    assert_eq!(actual, expected);
    socket
}

fn page(rows: &[Vec<u8>], cursor: Option<&str>) -> Vec<u8> {
    let mut section = Vec::new();
    if let Some(cursor) = cursor {
        number(&mut section, 5, 1);
        part(&mut section, 6, cursor.as_bytes());
    }
    part(&mut section, 16, FILTER);
    let mut response = Vec::new();
    part(&mut response, 1, &section);
    for row in rows {
        let mut entity = Vec::new();
        part(&mut entity, 3, row);
        part(&mut response, 7, &entity);
    }
    response
}

fn star_message(label: u8) -> Vec<u8> {
    let mut message = pinned_message();
    if label > 0 {
        part(&mut message, 43, &[8, label]);
    }
    message
}

fn message_rpc(listener: &TcpListener, starred: bool) {
    message_reply(&mut message_rpc_request(listener), starred);
}

fn message_rpc_request(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, actual) = next_rpc_with_body(listener, "get_message", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, &address());
    part(&mut expected, 100, HEADER);
    assert_eq!(actual, expected);
    socket
}

fn message_reply(socket: &mut BufReader<TcpStream>, starred: bool) {
    let mut response = Vec::new();
    part(&mut response, 1, &star_message(u8::from(starred)));
    reply(socket.get_mut(), &response, "");
}

fn label_rpc(listener: &TcpListener, applied: bool) {
    let method = if applied {
        "apply_message_label"
    } else {
        "remove_message_label"
    };
    let (mut socket, actual) = next_rpc_with_body(listener, method, AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, &address());
    part(&mut expected, 2, &[8, 1]);
    part(&mut expected, 100, HEADER);
    assert_eq!(actual, expected);
    reply(socket.get_mut(), &[], "");
}

fn change_event(revision: i64, tag: i64, label: i64) -> Value {
    let address = json!([[null, null, null, [null, "thread", [["one"]]]], "pin"]);
    json!([[[{"6":[revision],"8":[[{"12":tag,"56":[address,null,[label]]}]]}]]])
}

fn send(poll: &mut BufReader<TcpStream>, aid: i64, event: Value) {
    let body = frame(&json!([[aid, event]]));
    write!(poll.get_mut(), "{:x}\r\n", body.len()).unwrap();
    poll.get_mut().write_all(&body).unwrap();
    poll.get_mut().write_all(b"\r\n").unwrap();
}
