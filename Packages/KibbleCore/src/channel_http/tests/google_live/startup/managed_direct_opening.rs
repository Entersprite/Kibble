use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::member,
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::{
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::{ColumnValue, ProjectionQuery},
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const CUTOFF: &str = "2026-09-21T14:13:20.123456Z";

#[tokio::test]
async fn direct_opening_restores_hidden_history_fences_and_checks_provider_addresses() {
    let directory = Directory::new();
    seed_removed(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (hide_pushed, pushed) = oneshot::channel();
    let (release, answer) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let world = [
            world_dm("pair", "peer", DmState::Hidden),
            world_dm("block", "blocked-member", DmState::Blocked),
            world_dm("departure", "departed-member", DmState::Departed),
            world_dm("duplicate-a", "ambiguous-member", DmState::Hidden),
            world_dm("duplicate-b", "ambiguous-member", DmState::Hidden),
            world_dm("race", "race-member", DmState::Hidden),
        ];
        directory_read(&listener, &world);
        unhide(&listener, "pair", "pair");
        for _ in 0..3 {
            directory_read(&listener, &world);
        }

        directory_read(&listener, &world);
        create_dm(&listener, "fresh-member", "fresh");
        unhide(&listener, "fresh", "fresh");

        directory_read(&listener, &world);
        create_dm(&listener, "unconfirmed-member", "unknown");
        unhide(&listener, "unknown", "unrelated");
        directory_read(&listener, &world);
        let (mut socket, request) = next_rpc_with_body(&listener, "hide_group", AUTH);
        assert_eq!(request, unhide_request("race"));
        let hidden = json!([[[{"6":[21],"8":[[
            {"12":16,"15":[[null,null,["race"]],true]}
        ]]}]]]);
        let bytes = frame(&json!([[2, hidden]]));
        write!(poll.get_mut(), "{:x}\r\n", bytes.len()).unwrap();
        poll.get_mut().write_all(&bytes).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        hide_pushed.send(()).unwrap();
        answer.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(socket.get_mut(), &visibility_reply("race"), "");

        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(18), async {
        assert_eq!(
            ready(&owner).await["capabilities"]["canOpenDirectConversations"],
            true
        );
        assert_failure(
            receive(open(&owner, "self", "self")).await,
            "invalidRequest",
        );
        assert_eq!(conversation_cutoff(&directory, "dm/pair"), None);
        let reopened = successful(receive(open(&owner, "reopen", "peer")).await);
        assert_eq!(reopened["id"], "dm/pair");
        assert_eq!(reopened["kind"], "directMessage");
        assert_eq!(reopened["members"], json!(["self", "peer"]));
        assert_eq!(reopened["historyClearedBefore"], CUTOFF);
        assert!(conversation_cutoff(&directory, "dm/pair").unwrap() > 0.0);
        assert!(!message_exists(&directory, "cleared"));
        assert!(message_exists(&directory, "after-clear"));
        assert_eq!(operation(&owner, "reopen").await["result"], reopened);
        assert_eq!(
            successful(receive(open(&owner, "reopen", "peer")).await),
            reopened
        );
        assert_failure(
            receive(open(&owner, "reopen", "different")).await,
            "operationConflict",
        );

        assert_failure(
            receive(open(&owner, "blocked", "blocked-member")).await,
            "notAuthorized",
        );
        assert_failure(
            receive(open(&owner, "departed", "departed-member")).await,
            "notAuthorized",
        );
        assert_failure(
            receive(open(&owner, "ambiguous", "ambiguous-member")).await,
            "providerFailure",
        );
        for op in ["blocked", "departed", "ambiguous"] {
            assert_eq!(operation(&owner, op).await["state"], "accepted");
        }

        let new = successful(receive(open(&owner, "create", "fresh-member")).await);
        assert_eq!(new["id"], "dm/fresh");
        assert_eq!(new["members"], json!(["self", "fresh-member"]));
        assert_eq!(conversation_cutoff(&directory, "dm/fresh"), Some(0.0));
        assert_eq!(
            successful(receive(open(&owner, "create", "fresh-member")).await),
            new
        );

        assert_failure(
            receive(open(&owner, "unknown", "unconfirmed-member")).await,
            "operationUnknown",
        );
        assert_eq!(operation(&owner, "unknown").await["state"], "unknown");
        assert_failure(
            receive(open(&owner, "unknown", "unconfirmed-member")).await,
            "operationUnknown",
        );
        assert_eq!(conversation_cutoff(&directory, "dm/unknown"), None);

        let stream = live(&owner);
        let pending = open(&owner, "raced", "race-member");
        pushed.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events.iter().any(|event| {
                event["type"] == "conversationRemoved" && event["conversationID"] == "dm/race"
            }) {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        release.send(()).unwrap();
        assert_failure(receive(pending).await, "operationUnknown");
        assert_eq!(operation(&owner, "raced").await["state"], "unknown");
        assert_eq!(conversation_cutoff(&directory, "dm/race"), None);
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn open(owner: &EmbeddedHost, op: &str, peer: &str) -> PendingRequest {
    submit_control(
        owner,
        op,
        "openDirectConversation",
        json!({
            "operationID":op,"memberID":peer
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

pub(super) fn dm(id: &str) -> Vec<u8> {
    let mut pair = Vec::new();
    part(&mut pair, 1, id.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 3, &pair);
    group
}

enum DmState {
    Hidden,
    Blocked,
    Departed,
}

fn world_dm(id: &str, peer: &str, state: DmState) -> Vec<u8> {
    let mut item = Vec::new();
    part(&mut item, 1, &dm(id));
    part(&mut item, 2, &[8, 7]);
    let mut read = Vec::new();
    match state {
        DmState::Hidden => {
            number(&mut read, 9, 1_791_000_000_000_000);
            number(&mut read, 19, 0);
        }
        DmState::Blocked => number(&mut read, 15, 1),
        DmState::Departed => number(&mut read, 16, 3),
    }
    part(&mut item, 4, &read);
    let mut membership = Vec::new();
    for id in ["self", peer] {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        part(&mut membership, 1, &user);
    }
    part(&mut item, 6, &membership);
    number(&mut item, 19, 1);
    item
}

fn directory_read(listener: &TcpListener, world: &[Vec<u8>]) {
    respond(
        listener,
        "paginated_world",
        AUTH,
        WORLD_REQUEST,
        &directory_page(20, world),
    );
}

fn create_dm(listener: &TcpListener, peer: &str, id: &str) {
    let mut user = Vec::new();
    part(&mut user, 1, peer.as_bytes());
    let mut request = Vec::new();
    part(&mut request, 1, &user);
    part(&mut request, 7, &member(peer, 0));
    part(&mut request, 100, HEADER);
    let mut group = Vec::new();
    part(&mut group, 1, &dm(id));
    number(&mut group, 33, 1);
    let mut response = Vec::new();
    part(&mut response, 1, &group);
    for person in ["self", peer] {
        let mut address = Vec::new();
        part(&mut address, 1, &member(person, 0));
        part(&mut address, 3, &dm(id));
        let mut row = Vec::new();
        part(&mut row, 1, &address);
        number(&mut row, 3, 2);
        part(&mut response, 4, &row);
    }
    respond(listener, "create_dm", AUTH, &request, &response);
}

fn unhide(listener: &TcpListener, expected: &str, returned: &str) {
    respond(
        listener,
        "hide_group",
        AUTH,
        &unhide_request(expected),
        &visibility_reply(returned),
    );
}

fn unhide_request(id: &str) -> Vec<u8> {
    let mut request = Vec::new();
    part(&mut request, 1, &dm(id));
    number(&mut request, 2, 0);
    part(&mut request, 100, HEADER);
    request
}

fn visibility_reply(conversation: &str) -> Vec<u8> {
    let mut id = Vec::new();
    part(&mut id, 1, &[10, 4, b's', b'e', b'l', b'f']);
    part(&mut id, 2, &dm(conversation));
    let mut read = Vec::new();
    part(&mut read, 1, &id);
    number(&mut read, 9, 0);
    let mut response = Vec::new();
    part(&mut response, 1, &read);
    response
}

fn seed_removed(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    host.commit_provider(
        &provider,
        &ProviderDelivery {
            id: "prior-dm",
            events: &[
                br#"{"type":"conversationUpdated","conversation":{"id":"dm/pair","kind":"directMessage","members":["self","peer"]}}"#,
                br#"{"type":"messageReceived","message":{"id":"cleared","conversationID":"dm/pair","threadID":"cleared","sender":"peer","text":"clear","createdAt":"2026-09-20T14:13:20.000000Z"}}"#,
                br#"{"type":"messageReceived","message":{"id":"after-clear","conversationID":"dm/pair","threadID":"after-clear","sender":"peer","text":"keep","createdAt":"2026-09-22T14:13:20.000000Z"}}"#,
                br#"{"type":"conversationRemoved","conversationID":"dm/pair","historyBefore":"2026-09-21T14:13:20.123456Z"}"#,
            ],
            previous_checkpoint: None,
            checkpoint: None,
            is_live: false,
        },
        now(),
    ).unwrap();
}

fn conversation_cutoff(directory: &Directory, id: &str) -> Option<f64> {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut value = None;
            storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |mut row| {
                row.visit(|name, cell| {
                    if name == b"historyClearedBefore" {
                        value = Some(match cell {
                            ColumnValue::Real(at) => at,
                            ColumnValue::Null => 0.0,
                            _ => panic!("expected cutoff timestamp"),
                        });
                    }
                    Ok(())
                })
            })?;
            Ok(value)
        })
        .unwrap()
}

fn message_exists(directory: &Directory, id: &str) -> bool {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut exists = false;
            storage.read_projection(ProjectionQuery::RawMessage(id.as_bytes()), |_| {
                exists = true;
                Ok(())
            })?;
            Ok(exists)
        })
        .unwrap()
}
