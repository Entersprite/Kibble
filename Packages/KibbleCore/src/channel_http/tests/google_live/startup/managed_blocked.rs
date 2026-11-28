use super::{
    managed_batch::{BatchCookies, batch, batch_context},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_own_status::{boot, bootstrap, collect, live},
    managed_profiles::member,
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const PERSON: &str = "fixture-person";
const ROOM: &str = "space/fixture";

#[tokio::test]
async fn blocked_people_confirm_once_and_recheck_lists_superseded_by_a_push() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (refreshed, refresh_done) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut user = Vec::new();
        part(&mut user, 1, PERSON.as_bytes());
        number(&mut user, 2, 1);
        let mut listed = Vec::new();
        part(&mut listed, 1, &user);

        list_people(&listener, &listed);
        let mut query = Vec::new();
        let mut id = Vec::new();
        part(&mut id, 1, PERSON.as_bytes());
        let mut address = Vec::new();
        part(&mut address, 1, &id);
        part(&mut query, 1, &address);
        part(&mut query, 100, HEADER);
        let mut profiles = Vec::new();
        part(&mut profiles, 1, &member(PERSON, 1, "Blocked helper"));
        part(&mut profiles, 1, &member("unrelated", 0, "Unrequested"));
        respond(&listener, "get_members", AUTH, &query, &profiles);

        let mut expected = Vec::new();
        part(&mut expected, 1, &user);
        number(&mut expected, 3, 0);
        number(&mut expected, 4, 0);
        part(&mut expected, 100, HEADER);

        list_people(&listener, &listed);
        respond(&listener, "block_entity", AUTH, &expected, b"\xff");
        list_people(&listener, &listed);

        list_people(&listener, &listed);
        respond(&listener, "block_entity", AUTH, &expected, b"\xff");
        list_people(&listener, &[]);
        refresh(&listener, &[world_item("one", 30, false)]);

        list_people(&listener, &[]);
        refresh(
            &listener,
            &[world_item("one", 30, false), world_item("added", 31, false)],
        );
        refreshed.send(()).unwrap();

        let mut stale = people_request(&listener);
        let push = frame(&json!([[2, [[[ {"6":[21],"8":[[{"12":31}]]} ]]]]]));
        write!(poll.get_mut(), "{:x}\r\n", push.len()).unwrap();
        poll.get_mut().write_all(&push).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        refresh(&listener, &[world_item("from-push", 32, false)]);
        reply(stale.get_mut(), &listed, "");
        list_people(&listener, &[]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    let unblock = |operation: &str, person: &str| {
        request(
            &owner,
            operation,
            "unblockPerson",
            json!({"operationID":operation,"person":person}),
        )
    };
    time::timeout(Duration::from_secs(15), async {
        let capabilities = ready(&owner).await["capabilities"]["extendedFlags"].clone();
        assert!(has_flag(&capabilities, "blockedPeople"));
        assert!(!has_flag(&capabilities, "blockedConversations"));
        assert_failure(
            receive(request(
                &owner,
                "rooms",
                "getBlockedConversations",
                json!({}),
            ))
            .await,
            "unsupportedOperation",
        );
        assert_failure(receive(unblock("self", "self")).await, "invalidRequest");
        assert_eq!(
            successful(receive(request(&owner, "people", "getBlockedPeople", json!({}))).await),
            json!([{"id":PERSON,"name":"Blocked helper"}])
        );
        assert_failure(
            receive(unblock("ambiguous", PERSON)).await,
            "operationUnknown",
        );
        assert_failure(
            receive(unblock("ambiguous", PERSON)).await,
            "operationUnknown",
        );
        assert_eq!(
            successful(receive(unblock("confirmed", PERSON)).await),
            json!([])
        );
        assert_eq!(
            successful(receive(unblock("confirmed", PERSON)).await),
            json!([])
        );
        let stream = live(&owner);
        assert_eq!(
            successful(receive(unblock("absent", PERSON)).await),
            json!([])
        );
        refresh_done.await.unwrap();
        assert_eq!(
            successful(receive(request(&owner, "after-push", "getBlockedPeople", json!({}))).await),
            json!([])
        );
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events.iter().any(|event| {
                event["type"] == "conversationsChanged"
                    && event["conversations"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["id"] == "space/from-push")
            }) {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        assert!(events.contains(&json!({"type":"resourceSyncChanged",
            "syncStatus":{"resource":"directory","phase":"catchingUp"}})));
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn blocked_conversations_use_the_home_batch_scope_and_confirm_an_addressed_unblock() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (refreshed, refresh_done) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let rows = json!([[[[ROOM, "fixture", 2], "Fixture Room"]]]);
        let id = batch_reply(&listener, "abmOGd", json!([]), &rows);
        assert!((101_000..=109_999).contains(&id));
        assert_eq!(
            batch_reply(&listener, "abmOGd", json!([]), &rows),
            id + 100_000
        );
        assert_eq!(
            batch_reply(
                &listener,
                "BFhA9d",
                json!([null, [ROOM, "fixture", 2], false, false]),
                &json!([])
            ),
            id + 200_000
        );
        assert_eq!(
            batch_reply(&listener, "abmOGd", json!([]), &json!([])),
            id + 300_000
        );
        refresh(&listener, &[world_item("fixture", 31, false)]);
        refreshed.send(()).unwrap();
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(
            crate::service_wire::host::runtime::GoogleStart {
                batch: Some(batch_context()),
                ..bootstrap()
            },
            transport,
            BatchCookies::new(cookies),
        )
        .unwrap();
    time::timeout(Duration::from_secs(12), async {
        let capabilities = ready(&owner).await["capabilities"]["extendedFlags"].clone();
        assert!(has_flag(&capabilities, "blockedPeople"));
        assert!(has_flag(&capabilities, "blockedConversations"));
        assert_eq!(
            successful(
                receive(request(
                    &owner,
                    "rooms",
                    "getBlockedConversations",
                    json!({})
                ))
                .await
            ),
            json!([{"id":ROOM,"name":"Fixture Room"}])
        );
        for id in ["unblock", "replay"] {
            assert_eq!(
                successful(
                    receive(request(
                        &owner,
                        id,
                        "unblockConversation",
                        json!({"operationID":"room-unblock","conversation":ROOM})
                    ))
                    .await
                ),
                json!([])
            );
        }
        refresh_done.await.unwrap();
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn request(owner: &EmbeddedHost, id: &str, operation: &str, payload: Value) -> PendingRequest {
    submit_control(owner, id, operation, payload, context("session"))
}

fn has_flag(flags: &Value, flag: &str) -> bool {
    flags.as_array().unwrap().iter().any(|value| value == flag)
}

fn people_request(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, request) = next_rpc_with_body(listener, "list_blocked_users", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 100, HEADER);
    assert_eq!(request, expected);
    socket
}

fn list_people(listener: &TcpListener, rows: &[u8]) {
    reply(people_request(listener).get_mut(), rows, "");
}

fn refresh(listener: &TcpListener, items: &[Vec<u8>]) {
    respond(
        listener,
        "paginated_world",
        AUTH,
        WORLD_REQUEST,
        &directory_page(20, items),
    );
}

fn batch_reply(listener: &TcpListener, rpc: &str, payload: Value, rows: &Value) -> i64 {
    let (mut socket, id) = batch(listener, "BATCH=initial", rpc, "/app/home", payload);
    let rows = serde_json::to_string(rows).unwrap();
    let frame = serde_json::to_string(&json!([["wrb.fr", rpc, rows, null, null, null]])).unwrap();
    reply(
        socket.get_mut(),
        format!(")]}}'\n{}\n{frame}\n", frame.len() + 1).as_bytes(),
        "",
    );
    id
}
