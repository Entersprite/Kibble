use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_history::{message, topic, wait_ready},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};
use crate::storage::{MediaProjection, ProjectionQuery};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const AVATAR: &str = "https://images.example/peer.png";

#[tokio::test]
async fn management_reads_project_scoped_permissions_and_preserve_opaque_participant_pages() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        details(&listener, "one", "one", 2);
        permissions(&listener);
        membership(&listener, "self", 4);
        roster(&listener, None, &[row("self", "one", 0, 2, 4)], None);

        details(&listener, "one", "foreign", 2);
        details(&listener, "new", "new", 79);

        roster(
            &listener,
            None,
            &[
                row("self", "one", 0, 2, 4),
                row("peer", "one", 0, 2, 3),
                row("unknown-kind", "one", 77, 2, 3),
            ],
            Some("next"),
        );
        profiles(&listener, &["peer", "self"]);
        permissions(&listener);
        roster(&listener, None, &[row("other-owner", "one", 0, 2, 4)], None);

        roster(
            &listener,
            Some("next"),
            &[row("request", "one", 0, 6, 91)],
            None,
        );
        profiles(&listener, &["request", "self"]);
        permissions(&listener);
        membership(&listener, "self", 4);
        roster(
            &listener,
            None,
            &[row("intruder", "foreign", 0, 2, 3)],
            None,
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        wait_ready(&owner).await;
        let first = successful(receive(detail(&owner, "space/one")).await);
        assert_eq!(first["description"], "A description");
        assert_eq!(first["guidelines"], "Be kind");
        assert_eq!(first["revision"], "82");
        assert_eq!(first["conversation"]["id"], "space/one");
        assert_eq!(first["conversation"]["title"], "New title");
        assert_eq!(first["membership"]["type"], "joined");
        assert_eq!(first["access"]["type"], "discoverable");
        assert_eq!(first["settings"]["canChangeAccess"], true);
        assert_eq!(first["settings"]["canChangeRequestToJoin"], true);
        assert_eq!(
            first["settings"]["permissions"][0]["audience"]["type"],
            "members"
        );
        assert_eq!(first["settings"]["permissions"][0]["isEditable"], true);
        assert_eq!(
            first["allowedActions"],
            json!(["details", "emoji", "identity", "rename", "settings"])
        );
        assert_failure(
            receive(detail(&owner, "space/one")).await,
            "providerFailure",
        );
        let unknown = successful(receive(detail(&owner, "space/new")).await);
        assert_eq!(unknown["membership"]["type"], "provider:79");
        assert_eq!(unknown["allowedActions"], json!([]));

        let first = successful(receive(participants(&owner, "space/one", None)).await);
        assert_eq!(first["participants"].as_array().unwrap().len(), 2);
        assert_eq!(
            first["participants"][0]["allowedRoles"],
            json!([
                {"type":"member"}, {"type":"owner"}, {"type":"manager"}
            ])
        );
        let peer = &first["participants"][1];
        assert_eq!(peer["member"]["displayName"], "Peer");
        assert_eq!(peer["isExternal"], true);
        assert_eq!(peer["isBlocked"], true);
        assert_eq!(
            peer["allowedActions"],
            json!(["removePerson", "setRole", "unblockPerson"])
        );
        let mut cache = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
        let mut sources = 0;
        let key = serde_json::to_vec(&json!({"type":"remoteImage","url":AVATAR})).unwrap();
        cache
            .read(|storage| {
                storage.read_media(
                    MediaProjection::VisibleSources {
                        key: &key,
                        now: now().timestamp() as f64,
                    },
                    |_| {
                        sources += 1;
                        Ok(())
                    },
                )
            })
            .unwrap();
        assert_eq!(sources, 1, "temporary participant avatar must be readable");

        let cursor = first["nextCursor"].as_str().unwrap();
        assert_failure(
            receive(participants(&owner, "space/new", Some(cursor))).await,
            "invalidRequest",
        );
        let second = successful(receive(participants(&owner, "space/one", Some(cursor))).await);
        assert_eq!(second["nextCursor"], Value::Null);
        assert_eq!(
            second["participants"][0]["member"],
            json!({"id":"request","kind":"human"})
        );
        assert_eq!(second["participants"][0]["role"]["type"], "provider:91");
        assert_eq!(
            second["participants"][0]["allowedActions"],
            json!(["rejectRequest"])
        );
        assert_failure(
            receive(participants(&owner, "space/one", None)).await,
            "providerFailure",
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn detail(owner: &EmbeddedHost, conversation: &str) -> PendingRequest {
    submit_control(
        owner,
        "details",
        "getConversationDetails",
        json!({"conversationID":conversation}),
        context("session"),
    )
}

fn participants(owner: &EmbeddedHost, conversation: &str, cursor: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        "participants",
        "getParticipants",
        json!({"conversationID":conversation,"cursor":cursor}),
        context("session"),
    )
}

pub(super) fn group(space: &str) -> Vec<u8> {
    let mut id = Vec::new();
    part(&mut id, 1, space.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &id);
    group
}

fn details(listener: &TcpListener, expected: &str, actual: &str, state: u64) {
    let request = details_request(expected);
    let mut audience = Vec::new();
    part(&mut audience, 2, &[10, 3, b'o', b'r', b'g']);
    number(&mut audience, 4, 1);
    let mut audiences = Vec::new();
    part(&mut audiences, 1, &audience);
    let mut find = Vec::new();
    number(&mut find, 1, 24);
    part(&mut find, 3, &audiences);
    let mut permissions = Vec::new();
    part(&mut permissions, 1, &find);
    part(&mut permissions, 1, &[8, 25]);
    part(&mut permissions, 1, &[8, 22]);
    part(&mut permissions, 1, &[8, 23, 18, 6, 8, 1, 16, 1, 48, 1]);
    let mut metadata = Vec::new();
    part(&mut metadata, 1, b"A description");
    part(&mut metadata, 2, b"Be kind");
    let mut row = Vec::new();
    part(&mut row, 1, &group(actual));
    part(&mut row, 2, b"New title");
    number(&mut row, 13, 82);
    number(&mut row, 33, 4);
    part(&mut row, 37, &metadata);
    part(&mut row, 48, &permissions);
    let mut answer = Vec::new();
    part(&mut answer, 1, &row);
    number(&mut answer, 6, state);
    part(&mut answer, 13, &audience);
    respond(listener, "get_group", AUTH, &request, &answer);
}

pub(super) fn member(id: &str, kind: u64) -> Vec<u8> {
    let mut user = Vec::new();
    part(&mut user, 1, id.as_bytes());
    if kind != 0 {
        number(&mut user, 2, kind);
    }
    let mut member = Vec::new();
    part(&mut member, 1, &user);
    member
}

pub(super) fn address(id: &str, space: &str, kind: u64) -> Vec<u8> {
    let mut address = Vec::new();
    part(&mut address, 1, &member(id, kind));
    part(&mut address, 3, &group(space));
    address
}

pub(super) fn row(id: &str, space: &str, kind: u64, state: u64, role: u64) -> Vec<u8> {
    let mut row = Vec::new();
    part(&mut row, 1, &address(id, space, kind));
    number(&mut row, 3, state);
    number(&mut row, 5, role);
    row
}

fn permissions(listener: &TcpListener) {
    let mut request = Vec::new();
    part(&mut request, 1, &address("self", "one", 0));
    part(&mut request, 100, HEADER);
    let mut row = Vec::new();
    part(&mut row, 1, &address("self", "one", 0));
    for grant in [2, 3, 4, 6, 14, 60] {
        number(&mut row, 2, grant);
    }
    let mut explicit = Vec::new();
    for (grant, bit) in [(3, 0), (14, 0), (65, 1), (67, 1), (68, 1)] {
        number(&mut explicit, grant, bit);
    }
    part(&mut row, 3, &explicit);
    let mut answer = Vec::new();
    part(&mut answer, 1, &row);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &request,
        &answer,
    );
}

fn membership(listener: &TcpListener, viewer: &str, role: u64) {
    let mut request = Vec::new();
    part(&mut request, 2, &address(viewer, "one", 0));
    part(&mut request, 100, HEADER);
    let mut answer = Vec::new();
    part(&mut answer, 2, &row(viewer, "one", 0, 2, role));
    respond(listener, "get_membership", AUTH, &request, &answer);
}

pub(super) fn roster(
    listener: &TcpListener,
    token: Option<&str>,
    rows: &[Vec<u8>],
    next: Option<&str>,
) {
    let mut request = Vec::new();
    number(&mut request, 2, 4);
    number(&mut request, 2, 5);
    if let Some(token) = token {
        part(&mut request, 4, token.as_bytes());
    }
    part(&mut request, 5, &group("one"));
    number(&mut request, 7, 1);
    part(&mut request, 100, HEADER);
    let mut answer = Vec::new();
    for row in rows {
        part(&mut answer, 1, row);
    }
    if let Some(next) = next {
        part(&mut answer, 3, next.as_bytes());
    }
    respond(listener, "list_members", AUTH, &request, &answer);
}

fn profiles(listener: &TcpListener, ids: &[&str]) {
    let mut request = Vec::new();
    for id in ids {
        part(&mut request, 1, &member(id, 0));
    }
    part(&mut request, 100, HEADER);
    let mut answer = Vec::new();
    for (id, name, org) in [
        ("self", "Viewer", "org"),
        ("peer", "Peer", "external"),
        ("foreign", "Foreign", "org"),
    ] {
        let mut address = Vec::new();
        part(&mut address, 1, id.as_bytes());
        let mut user = Vec::new();
        part(&mut user, 1, &address);
        part(&mut user, 2, name.as_bytes());
        if id == "peer" {
            part(&mut user, 3, AVATAR.as_bytes());
            part(&mut user, 13, &[8, 1]);
        }
        let mut customer_id = Vec::new();
        part(&mut customer_id, 1, org.as_bytes());
        let mut customer = Vec::new();
        part(&mut customer, 1, &customer_id);
        let mut organization = Vec::new();
        part(&mut organization, 2, &customer);
        part(&mut user, 12, &organization);
        let mut row = Vec::new();
        part(&mut row, 1, &user);
        part(&mut answer, 1, &row);
    }
    respond(listener, "get_members", AUTH, &request, &answer);
}

#[tokio::test]
async fn space_directory_and_preview_keep_unjoined_rooms_out_of_the_replica() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        search_directory(&listener, None, &[("joined", 2), ("meet", 3)], Some("next"));
        let (mut meet, body) = next_rpc_with_body(&listener, "get_group", AUTH);
        assert_eq!(body, details_request("meet"));
        reply(meet.get_mut(), &directory_details("meet", 10, 1), "");

        search_directory(
            &listener,
            Some("next"),
            &[("available", 3), ("stale", 3), ("also", 3)],
            Some("more"),
        );
        let mut held = std::collections::BTreeMap::new();
        for _ in 0..3 {
            let (socket, body) = next_rpc_with_body(&listener, "get_group", AUTH);
            let id = ["available", "stale", "also"]
                .into_iter()
                .find(|id| details_request(id) == body)
                .expect("addressed details");
            assert!(held.insert(id, socket).is_none());
        }
        for (id, state) in [("also", 3), ("stale", 2), ("available", 1)] {
            reply(
                held.get_mut(id).unwrap().get_mut(),
                &directory_details(id, 4, state),
                "",
            );
        }

        search_directory(&listener, Some("more"), &[("request", 3)], None);
        respond(
            &listener,
            "get_group",
            AUTH,
            &details_request("request"),
            &directory_details("request", 4, 6),
        );
        respond(
            &listener,
            "get_group",
            AUTH,
            &details_request("available"),
            &directory_details("available", 4, 3),
        );

        let mut input = Vec::new();
        number(&mut input, 1, 2);
        part(&mut input, 100, HEADER);
        let mut invitations = Vec::new();
        for (title, id) in [("Zebra room", "invite"), ("Other", "ignored")] {
            let mut row = Vec::new();
            part(&mut row, 1, title.as_bytes());
            part(&mut row, 2, &group(id));
            part(&mut invitations, 1, &row);
        }
        respond(&listener, "list_invited_rooms", AUTH, &input, &invitations);
        respond(
            &listener,
            "get_group",
            AUTH,
            &details_request("invite"),
            &directory_details("invite", 4, 1),
        );
        preview_page(&listener);
        profiles(&listener, &["peer"]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        let state = ready(&owner).await;
        assert!(
            state["capabilities"]["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("conversationPreview"))
        );
        let first = successful(receive(browse(&owner, "discover", "query", None)).await);
        assert_eq!(first["spaces"][0]["conversation"]["id"], "space/available");
        assert_eq!(first["spaces"][1]["conversation"]["id"], "space/also");
        assert_eq!(first["spaces"][0]["conversation"]["memberCount"], 7);
        assert_eq!(first["spaces"][0]["linkedGroupCount"], 2);
        assert_eq!(first["spaces"][0]["membership"]["type"], "provider:3");
        assert_eq!(first["spaces"][0]["allowedActions"], json!(["requestJoin"]));
        assert_eq!(first["spaces"].as_array().unwrap().len(), 2);

        let cursor = first["nextCursor"].as_str().unwrap();
        assert_failure(
            receive(browse(&owner, "discover", "changed", Some(cursor))).await,
            "invalidRequest",
        );
        let second = successful(receive(browse(&owner, "discover", "query", Some(cursor))).await);
        assert_eq!(second["spaces"][0]["membership"]["type"], "requested");
        assert_eq!(second["spaces"][0]["allowedActions"], json!([]));
        assert!(second["nextCursor"].is_null());
        let addressed = successful(receive(detail(&owner, "space/available")).await);
        assert_eq!(addressed["allowedActions"], json!(["requestJoin"]));

        let invites = successful(receive(browse(&owner, "spamInvitations", "ZEBRA", None)).await);
        assert_eq!(invites["spaces"][0]["conversation"]["id"], "space/invite");
        assert_eq!(invites["spaces"][0]["membership"]["type"], "invited");
        assert_eq!(
            invites["spaces"][0]["allowedActions"],
            json!(["acceptInvitation", "block", "declineInvitation"])
        );

        let preview = successful(
            receive(submit_control(
                &owner,
                "preview",
                "getConversationPreview",
                json!({"conversationID":"space/available"}),
                context("session"),
            ))
            .await,
        );
        assert_eq!(preview["messages"].as_array().unwrap().len(), 1);
        assert_eq!(preview["messages"][0]["id"], "root");
        assert_eq!(
            preview["messages"][0]["links"][0]["url"],
            "https://chat.google.com/room/one"
        );
        assert_eq!(preview["members"][0]["displayName"], "Peer");
        database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
            .read(|storage| {
                for query in [
                    ProjectionQuery::Conversation(b"space/available"),
                    ProjectionQuery::RawMessage(b"root"),
                    ProjectionQuery::NotificationMembers(&[b"peer"]),
                ] {
                    storage.read_projection(query, |_| {
                        panic!("read-only preview changed the account replica")
                    })?;
                }
                Ok(())
            })
            .unwrap();
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) fn browse(
    owner: &EmbeddedHost,
    scope: &str,
    query: &str,
    cursor: Option<&str>,
) -> PendingRequest {
    submit_control(
        owner,
        "browse",
        "browseSpaces",
        json!({
            "query":{"scope":{"type":scope},"text":query,"organization":{"type":"external"}},
            "cursor":cursor,
        }),
        context("session"),
    )
}

pub(super) fn search_directory(
    listener: &TcpListener,
    token: Option<&str>,
    rows: &[(&str, u64)],
    next: Option<&str>,
) {
    let mut request = Vec::new();
    number(&mut request, 1, 50);
    if let Some(token) = token {
        part(&mut request, 2, token.as_bytes());
    }
    number(&mut request, 4, 1);
    part(&mut request, 5, b"query");
    part(&mut request, 6, b"");
    part(
        &mut request,
        8,
        &[10, 12, 10, 4, 8, 3, 16, 2, 10, 4, 8, 2, 16, 0, 16, 1],
    );
    number(&mut request, 9, 0);
    part(&mut request, 100, HEADER);
    let mut answer = Vec::new();
    if let Some(next) = next {
        part(&mut answer, 1, next.as_bytes());
    }
    for &(id, state) in rows {
        let mut row = Vec::new();
        part(&mut row, 1, &group(id));
        number(&mut row, 6, state);
        if id == "available" {
            part(
                &mut row,
                10,
                &[10, 6, 8, 7, 16, 1, 24, 2, 10, 6, 8, 2, 16, 2, 24, 2],
            );
        }
        part(&mut answer, 2, &row);
    }
    respond(listener, "search_space_directory", AUTH, &request, &answer);
}

pub(super) fn details_request(id: &str) -> Vec<u8> {
    details_request_for_group(&group(id))
}

pub(super) fn details_request_for_group(group: &[u8]) -> Vec<u8> {
    let mut request = Vec::new();
    part(&mut request, 1, group);
    for option in [0, 1, 5, 7, 8, 9] {
        number(&mut request, 4, option);
    }
    number(&mut request, 5, 1);
    part(&mut request, 100, HEADER);
    request
}

fn directory_details(id: &str, kind: u64, state: u64) -> Vec<u8> {
    let mut group_body = Vec::new();
    part(&mut group_body, 1, &group(id));
    part(&mut group_body, 2, id.as_bytes());
    number(&mut group_body, 33, kind);
    let mut response = Vec::new();
    part(&mut response, 1, &group_body);
    number(&mut response, 6, state);
    response
}

fn preview_page(listener: &TcpListener) {
    let mut request = Vec::new();
    number(&mut request, 2, 50);
    number(&mut request, 3, 50);
    part(&mut request, 8, &group("available"));
    part(&mut request, 100, HEADER);
    let mut thread = Vec::new();
    part(&mut thread, 1, &topic("available", "root"));
    let mut root = message("available", "root", "root", 1_790_000_000_123_400);
    part(&mut root, 2, &[10, 6, 10, 4, b'p', b'e', b'e', b'r']);
    part(
        &mut root,
        10,
        b"Preview link https://chat.google.com/room/one",
    );
    let reply_row = message("available", "root", "reply", 1_790_000_000_123_450);
    part(&mut thread, 7, &reply_row);
    part(&mut thread, 7, &root);
    let mut response = Vec::new();
    part(&mut response, 1, &thread);
    respond(listener, "list_topics", AUTH, &request, &response);
}
