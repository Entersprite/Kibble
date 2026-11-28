use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{
        address, browse, details_request, group, member, roster, row, search_directory,
    },
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::{
    protobuf::read_field,
    service_wire::{
        ReplyResult,
        host::runtime::{EmbeddedHost, PendingRequest},
    },
    storage::ProjectionQuery,
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];

#[tokio::test]
async fn creation_commits_partial_invites_and_replays_without_creating_twice() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let (socket, body) = next_rpc_with_body(&listener, "create_group", AUTH);
        validate_create(&body, "New room");
        let mut answer = Vec::new();
        part(&mut answer, 1, &group_record("new", 88));
        part(
            &mut answer,
            4,
            &membership_row(&row("peer", "new", 0, 1, 2), 0),
        );
        part(
            &mut answer,
            4,
            &membership_row(&row("foreign", "unrelated", 0, 1, 2), 0),
        );
        reply(&mut socket.into_inner(), &answer, "");

        let (socket, body) = next_rpc_with_body(&listener, "create_group", AUTH);
        validate_create(&body, "Unknown");
        let mut answer = Vec::new();
        part(&mut answer, 1, &group_record("other", 89));
        part(&mut answer, 5, &[]);
        reply(&mut socket.into_inner(), &answer, "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        let account = ready(&owner).await;
        assert_eq!(account["capabilities"]["canCreateConversations"], true);
        assert_eq!(account["capabilities"]["canBrowseSpaces"], true);
        let created = successful(receive(create(&owner, "create", "New room")).await);
        assert_eq!(created["conversation"]["id"], "space/new");
        assert_eq!(created["conversation"]["members"], json!(["self", "peer"]));
        assert_eq!(created["failedMembers"], json!(["foreign"]));
        assert_eq!(operation(&owner, "create").await["result"], created);
        assert_eq!(
            successful(receive(create(&owner, "create", "New room")).await),
            created
        );
        assert_failure(
            receive(create(&owner, "create", "Changed")).await,
            "operationConflict",
        );
        assert!(has_room(&directory, "space/new"));
        assert_failure(
            receive(create(&owner, "unknown", "Unknown")).await,
            "operationUnknown",
        );
        assert_eq!(operation(&owner, "unknown").await["state"], "unknown");
        assert_failure(
            receive(create(&owner, "unknown", "Unknown")).await,
            "operationUnknown",
        );
        assert!(!has_room(&directory, "space/other"));
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn membership_writes_require_fresh_authority_and_confirm_addressed_changes() {
    let directory = Directory::new();
    retire_invite(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let grants = [2, 14, 60];
        group_view(&listener, "one", 2, 82, &grants, 3);
        group_view(&listener, "one", 2, 82, &grants, 3);
        update_members(
            &listener,
            "one",
            &["peer", "other"],
            None,
            &[
                membership_row(&row("peer", "one", 0, 1, 2), 0),
                membership_row(&row("other", "one", 0, 1, 2), 7),
            ],
        );
        group_view(&listener, "one", 2, 83, &grants, 3);

        group_view(&listener, "one", 2, 83, &grants, 3);
        membership(&listener, "one", "peer", 2, 3);
        membership(&listener, "one", "self", 2, 3);
        let mut update = Vec::new();
        number(&mut update, 2, 6);
        part(&mut update, 3, &[10, 4, b'p', b'e', b'e', b'r']);
        part(&mut update, 4, &group("one"));
        let mut request = Vec::new();
        part(&mut request, 1, &update);
        part(&mut request, 100, HEADER);
        let mut bad_echo = Vec::new();
        part(
            &mut bad_echo,
            1,
            &membership_row(&row("peer", "foreign", 0, 2, 6), 0),
        );
        respond(
            &listener,
            "update_membership_role",
            AUTH,
            &request,
            &bad_echo,
        );
        membership(&listener, "one", "peer", 2, 6);
        group_view(&listener, "one", 2, 84, &grants, 3);

        group_view(&listener, "invited", 1, 90, &[], 0);
        update_members(
            &listener,
            "invited",
            &["self"],
            Some(2),
            &[membership_row(&row("self", "invited", 0, 2, 3), 0)],
        );
        group_view(&listener, "invited", 2, 91, &[], 3);

        search_directory(&listener, None, &[("public", 3)], None);
        group_view(&listener, "public", 1, 100, &[], 0);
        group_view(&listener, "public", 1, 100, &[], 0);
        let mut request = Vec::new();
        part(&mut request, 2, &member("self", 0));
        part(&mut request, 4, &group("public"));
        number(&mut request, 9, 1);
        part(&mut request, 100, HEADER);
        let mut answer = Vec::new();
        part(
            &mut answer,
            2,
            &membership_row(&row("self", "public", 0, 6, 2), 0),
        );
        respond(&listener, "create_membership", AUTH, &request, &answer);
        group_view(&listener, "public", 6, 101, &[], 0);

        group_view(&listener, "one", 2, 84, &grants, 4);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let add = json!({"type":"addPeople","members":["peer","other"]});
        assert!(matches!(
            receive(edit(&owner, "stale", "space/one", Some("81"), add.clone())).await,
            ReplyResult::Failure { code, details: Some(details) }
                if code == "providerFailure" && details["message"].as_str().unwrap().contains("Reload")
        ));
        assert_eq!(operation(&owner, "stale").await["state"], "accepted");

        let added = successful(receive(edit(&owner, "add", "space/one", Some("82"), add.clone())).await);
        assert_eq!(added["isConfirmed"], true);
        assert_eq!(added["failedMembers"], json!(["other"]));
        assert_eq!(added["details"]["revision"], "83");
        assert_eq!(successful(receive(edit(&owner, "add", "space/one", Some("82"), add)).await), added);

        let role = json!({"type":"setRole","member":"peer","role":{"type":"manager"}});
        let changed = successful(receive(edit(&owner, "role", "space/one", Some("83"), role)).await);
        assert_eq!(changed["details"]["revision"], "84");

        assert!(!has_room(&directory, "space/invited"));
        let joined = successful(receive(edit(
            &owner, "accept", "space/invited", Some("90"), json!({"type":"acceptInvitation"}),
        )).await);
        assert_eq!(joined["details"]["membership"]["type"], "joined");
        assert_eq!(joined["details"]["revision"], "91");
        assert!(has_room(&directory, "space/invited"));
        let discovered = successful(receive(browse(&owner, "discover", "query", None)).await);
        assert_eq!(discovered["spaces"][0]["allowedActions"], json!(["requestJoin"]));
        let requested = successful(receive(edit(
            &owner, "request-join", "space/public", Some("100"), json!({"type":"requestJoin"}),
        )).await);
        assert_eq!(requested["details"]["membership"]["type"], "requested");
        assert!(!has_room(&directory, "space/public"));


        assert_failure(receive(edit(
            &owner, "leave", "space/one", Some("84"), json!({"type":"leave"}),
        )).await, "notAuthorized");
        assert!(has_room(&directory, "space/one"));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn create(owner: &EmbeddedHost, id: &str, name: &str) -> PendingRequest {
    submit_control(
        owner,
        id,
        "createConversation",
        json!({
            "operationID":id,"draft":{
                "kind":"space","name":name,"description":"Description","members":["self","peer","foreign","peer"],
                "access":{"type":"restricted"}
            }
        }),
        context("session"),
    )
}

fn edit(
    owner: &EmbeddedHost,
    id: &str,
    conversation: &str,
    revision: Option<&str>,
    mutation: Value,
) -> PendingRequest {
    submit_control(
        owner,
        id,
        "mutateConversation",
        json!({
            "operationID":id,"conversationID":conversation,"expectedRevision":revision,"mutation":mutation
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

fn retire_invite(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    host.commit_provider(
        &provider,
        &ProviderDelivery {
            id: "prior-membership-loss",
            events: &[br#"{"type":"conversationRemoved","conversationID":"space/invited"}"#],
            previous_checkpoint: None,
            checkpoint: None,
            is_live: false,
        },
        now(),
    )
    .unwrap();
}

fn has_room(directory: &Directory, id: &str) -> bool {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut exists = false;
            storage.read_projection(ProjectionQuery::Conversation(id.as_bytes()), |_| {
                exists = true;
                Ok(())
            })?;
            Ok(exists)
        })
        .unwrap()
}

fn validate_create(body: &[u8], name: &str) {
    let mut group = Vec::new();
    part(&mut group, 1, name.as_bytes());
    for id in ["peer", "foreign"] {
        let mut info = Vec::new();
        part(&mut info, 1, &member(id, 0));
        // MemberId and InviteeInfo contain the same UserId wrapper.
        part(&mut group, 8, &info);
    }
    let mut details = Vec::new();
    part(&mut details, 1, b"Description");
    part(&mut group, 12, &details);
    number(&mut group, 13, 4);
    let mut expected = Vec::new();
    part(&mut expected, 1, &group);
    let local_field = read_field(&body[expected.len()..]).unwrap();
    assert_eq!(local_field.number, 3);
    let local_id =
        &body[expected.len() + local_field.payload_start..expected.len() + local_field.end];
    assert!(uuid::Uuid::parse_str(std::str::from_utf8(local_id).unwrap()).is_ok());
    part(&mut expected, 3, local_id);
    number(&mut expected, 4, 0);
    part(&mut expected, 100, HEADER);
    assert_eq!(body, expected);
}

fn group_record(id: &str, revision: u64) -> Vec<u8> {
    let mut found = Vec::new();
    part(&mut found, 1, &group(id));
    part(&mut found, 2, id.as_bytes());
    number(&mut found, 13, revision);
    number(&mut found, 33, 4);
    found
}

fn group_view(
    listener: &TcpListener,
    id: &str,
    state: u64,
    revision: u64,
    grants: &[u64],
    role: u64,
) {
    let mut answer = Vec::new();
    part(&mut answer, 1, &group_record(id, revision));
    number(&mut answer, 6, state);
    respond(listener, "get_group", AUTH, &details_request(id), &answer);
    if state != 2 {
        return;
    }
    let mut expected = Vec::new();
    part(&mut expected, 1, &address("self", id, 0));
    part(&mut expected, 100, HEADER);
    let mut caps = Vec::new();
    part(&mut caps, 1, &address("self", id, 0));
    for &grant in grants {
        number(&mut caps, 2, grant);
    }
    let mut answer = Vec::new();
    part(&mut answer, 1, &caps);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &expected,
        &answer,
    );
    membership(listener, id, "self", 2, role);
    if role == 4 {
        assert_eq!(id, "one");
        roster(listener, None, &[row("self", id, 0, 2, 4)], None);
    }
}

fn membership(listener: &TcpListener, id: &str, person: &str, state: u64, role: u64) {
    let mut expected = Vec::new();
    part(&mut expected, 2, &address(person, id, 0));
    part(&mut expected, 100, HEADER);
    let mut answer = Vec::new();
    part(&mut answer, 2, &row(person, id, 0, state, role));
    respond(listener, "get_membership", AUTH, &expected, &answer);
}

fn update_members(
    listener: &TcpListener,
    id: &str,
    people: &[&str],
    state: Option<u64>,
    results: &[Vec<u8>],
) {
    let mut expected = Vec::new();
    for &person in people {
        part(&mut expected, 2, &member(person, 0));
    }
    if let Some(state) = state {
        number(&mut expected, 3, state);
    }
    part(&mut expected, 4, &group(id));
    part(&mut expected, 100, HEADER);
    let mut answer = Vec::new();
    for result in results {
        part(&mut answer, 2, result);
    }
    respond(listener, "create_membership", AUTH, &expected, &answer);
}

fn membership_row(membership: &[u8], reason: u64) -> Vec<u8> {
    let mut result = Vec::new();
    part(&mut result, 1, membership);
    number(&mut result, 2, reason);
    result
}
