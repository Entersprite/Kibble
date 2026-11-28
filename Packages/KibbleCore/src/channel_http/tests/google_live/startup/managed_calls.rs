use super::{
    managed_call_driver::{control, device, next, read, report, signal},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{details_request, details_request_for_group, group},
    managed_meeting_links::{
        MeetingCookies, request as meet_request, resolve_request, shell, space,
    },
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::{
    service::Failure,
    service_wire::host::{
        EndpointError,
        runtime::{EmbeddedHost, PendingRequest},
    },
};
use std::string::ToString;

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const MEET_URL: &str = "https://meet.google.com/fixture";
const PUBLIC_CODE: &str = "abc-defg-hij";
const PUBLIC_LINK: &str = "https://meet.google.com/abc-defg-hij";
const TITLE: &str = "Verified planning";
const RING: &str = "MeetingInviteService/CreateMeetingInvite";
const CANCEL: &str = "MeetingInviteService/CancelMeetingInvite";
const DRIVER_TOKEN: &str = "device-fixture-token";

#[tokio::test]
async fn direct_call_ring_requires_one_verified_recipient_and_ready_audio() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, transport) = fixture();
    let meet = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = meet.local_addr().unwrap();
    let transport =
        transport.with_meet_endpoint(Url::parse(&format!("http://{endpoint}")).unwrap());
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let chat = thread::spawn(move || {
        let item = direct_item("peer");
        let mut poll = boot(&chat, false, core::slice::from_ref(&item));
        for (joining, peer) in [(false, "peer"), (true, "peer"), (true, "substitute")] {
            for _ in 0..2 {
                let group = dm_address("pair");
                let active = integration(1, 42);
                let calls = [&active[..]];
                group_reply_scoped(
                    &chat,
                    &group,
                    &details_request_for_group(&group),
                    1,
                    2,
                    if joining { &calls } else { &[] },
                );
                respond(
                    &chat,
                    "paginated_world",
                    AUTH,
                    WORLD_REQUEST,
                    &directory_page(20, &[direct_item(peer)]),
                );
                if peer != "peer" {
                    break;
                }
            }
        }
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let meet = thread::spawn(move || {
        let response = space(PUBLIC_CODE, PUBLIC_LINK);
        let token = "X-Goog-Meeting-Token: fixture-private-direct-token\r\n";
        shell(&meet);
        let mut socket = meet_request(
            &meet,
            "MeetingSpaceService/ResolveForHangoutsChat",
            b"\x08\x02\x10\x01\x3a\x04pair",
            None,
            None,
        );
        reply(socket.get_mut(), response.as_bytes(), token);
        let mut socket = meet_request(&meet, RING, &invite_body("peer"), None, Some(DRIVER_TOKEN));
        reply(
            socket.get_mut(),
            STANDARD.encode(b"\x0a\x07invited").as_bytes(),
            "",
        );
        let mut socket = meet_request(&meet, CANCEL, b"\x0a\x07invited", None, Some(DRIVER_TOKEN));
        reply(socket.get_mut(), b"", "");
        let mut socket = resolve_request(&meet, "fixture");
        reply(socket.get_mut(), response.as_bytes(), token);
    });
    owner
        .control(|host| host.register_call_driver(device(), || {}))
        .unwrap()
        .unwrap();
    owner
        .start_loopback(
            bootstrap(),
            transport,
            MeetingCookies::new(cookies, endpoint),
        )
        .unwrap();

    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let initial = successful(receive(read(&owner, None)).await);
        assert_eq!(initial["supportsExistingJoin"], true);
        assert_eq!(initial["recipients"], json!([]));
        let watched = read(&owner, initial["version"].as_str());
        owner.control(|host| host.commit_loopback_events("cache", "resolve-call-peer", &[
            br#"{"type":"membersResolved","members":[{"id":"peer","kind":"human","displayName":"Verified Peer"}]}"#,
        ], std::time::SystemTime::now().into())).unwrap().unwrap();
        let state = successful(receive(watched).await);
        let recipient = json!({"conversationID":"dm/pair","memberID":"peer","displayName":"Verified Peer"});
        assert_eq!(state["recipients"], json!([recipient]));
        let source = state["version"].as_str().unwrap().split_once(':').unwrap().0;
        let id = uuid::Uuid::new_v4().to_string();
        assert_failure(receive(direct_call(&owner, source, &id, "start", "foreign")).await, "notAuthorized");
        no_platform_call(&owner);
        let denied = Some(EndpointError::Refused(Failure::NotAuthorized));

        let pending = direct_call(&owner, source, &id, "start", "peer");
        let work = next(&owner).await;
        let ticket = &work["ticket"];
        assert_eq!(work["direct"], json!({"recipient":recipient,"ring":true}));
        assert_eq!(work["url"], PUBLIC_LINK);
        let state = successful(receive(read(&owner, None)).await);
        assert_eq!(state["call"]["recipient"], recipient);
        assert_eq!(state["call"]["direction"], "outgoing");
        assert!(state.get("conversationCall").is_none());
        assert!(!format!("{state}").contains("fixture-private-direct-token"));
        assert_eq!(signal(&owner, ticket, "device", RING, &invite_body("peer")).await.err(), denied);
        report(&owner, json!({"ticket":ticket,"kind":"audioReady"}));
        assert_eq!(signal(&owner, ticket, "device", RING, &invite_body("substitute")).await.err(), denied);
        signal(&owner, ticket, "device", RING, &invite_body("peer")).await.unwrap();
        assert_eq!(signal(&owner, ticket, "device", RING, &invite_body("peer")).await.err(), denied);
        report(&owner, json!({"ticket":ticket,"kind":"progress","phase":"ringing","muted":false,"remoteMuted":true}));
        report(&owner, json!({"ticket":ticket,"kind":"outcome","command":work["command"],"accepted":true}));
        let state = successful(receive(pending).await);
        assert_eq!(state["call"]["phase"], "ringing");
        assert_eq!(state["call"]["remoteMuted"], true);
        assert_failure(receive(direct_call(&owner, source, &id, "start", "peer")).await, "operationConflict");
        let stop = control(&owner, source, &id, "hangUp", None, "session");
        assert_eq!(next(&owner).await["kind"], "stop");
        assert_eq!(signal(&owner, ticket, "device", CANCEL, b"\x0a\x07foreign").await.err(),
            Some(EndpointError::Refused(Failure::AccountDisabled)));
        signal(&owner, ticket, "device", CANCEL, b"\x0a\x07invited").await.unwrap();
        report(&owner, json!({"ticket":ticket,"kind":"closed","failed":false}));
        assert_eq!(successful(receive(stop).await)["call"]["phase"], "ended");

        let id = uuid::Uuid::new_v4().to_string();
        let pending = direct_call(&owner, source, &id, "join", "peer");
        let work = next(&owner).await;
        assert_eq!(work["direct"], json!({"recipient":recipient,"ring":false}));
        assert_eq!(signal(&owner, &work["ticket"], "device", RING, &invite_body("peer")).await.err(), denied);
        report(&owner, json!({"ticket":work["ticket"],"kind":"outcome","command":work["command"],"accepted":true}));
        successful(receive(pending).await);
        report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
        let id = uuid::Uuid::new_v4().to_string();
        assert_failure(receive(direct_call(&owner, source, &id, "join", "peer")).await, "notAuthorized");
        no_platform_call(&owner);
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || {
        chat.join().unwrap();
        meet.join().unwrap();
    })
    .await
    .unwrap();
}

fn direct_call(
    owner: &EmbeddedHost,
    source: &str,
    id: &str,
    action: &str,
    peer: &str,
) -> PendingRequest {
    submit_control(
        owner,
        "direct-call",
        "controlCall",
        json!({"callID":id,"sourceID":source,"action":action,"recipient":{
            "conversationID":"dm/pair","memberID":peer,"displayName":"Untrusted request name"}}),
        context("session"),
    )
}

fn invite_body(peer: &str) -> Vec<u8> {
    let mut body = Vec::new();
    let mut callee = Vec::new();
    part(&mut body, 1, b"spaces/fictional");
    part(&mut callee, 2, peer.as_bytes());
    part(&mut body, 2, &callee);
    number(&mut body, 3, 2);
    number(&mut body, 4, 1);
    part(&mut body, 12, b"C9CEE47A-A53F-4328-9A62-F0CFC15173CC");
    body
}

pub(super) fn direct_item(peer: &str) -> Vec<u8> {
    let mut item = Vec::new();
    part(&mut item, 1, &dm_address("pair"));
    part(&mut item, 2, &[8, 7]);
    let mut pair = Vec::new();
    for id in ["self", peer] {
        let mut user = Vec::new();
        part(&mut user, 1, id.as_bytes());
        part(&mut pair, 1, &user);
    }
    part(&mut item, 6, &pair);
    number(&mut item, 19, 1);
    item
}

#[tokio::test]
async fn conversation_calls_verify_both_group_reads_and_never_create_on_join() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, transport) = fixture();
    let meet = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = meet.local_addr().unwrap();
    let transport =
        transport.with_meet_endpoint(Url::parse(&format!("http://{endpoint}")).unwrap());
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let stream = thread::spawn(move || {
        let mut poll = boot(
            &chat,
            false,
            &[world_item("one", 30, false), direct_group_world_item()],
        );
        let active = integration(1, 42);
        let replacement = integration(1, 43);
        let ended = integration(3, 42);
        let created = integration_with_reference(1, 42, PUBLIC_CODE, PUBLIC_LINK);
        group_reply(&chat, "one", 1, &[&active]);
        group_reply(&chat, "one", 2, &[]);
        group_reply(&chat, "one", 2, &[&active, &replacement]);
        group_reply(&chat, "one", 2, &[&ended]);
        group_reply(&chat, "one", 2, &[&created]);
        for _ in 0..2 {
            group_reply(&chat, "one", 2, &[&active]);
            group_reply(&chat, "one", 2, &[&active]);
        }
        for _ in 0..2 {
            let target = direct_group();
            group_reply_scoped(
                &chat,
                &target,
                &details_request_for_group(&target),
                3,
                2,
                &[&active],
            );
        }
        group_reply(&chat, "one", 2, &[&active]);
        group_reply(&chat, "one", 2, &[&replacement]);
        group_reply(&chat, "one", 2, &[&active]);
        group_reply(&chat, "one", 1, &[&active]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let provider = thread::spawn(move || {
        shell(&meet);
        let mut socket = meet_request(
            &meet,
            "MeetingSpaceService/ResolveForHangoutsChat",
            b"\x08\x00\x10\x02\x3a\x03one",
            None,
            None,
        );
        let response = space(PUBLIC_CODE, PUBLIC_LINK);
        let token = "X-Goog-Meeting-Token: fixture-group-token\r\n";
        reply(socket.get_mut(), response.as_bytes(), token);
        for _ in 0..5 {
            let mut socket = resolve_request(&meet, "fixture");
            reply(socket.get_mut(), response.as_bytes(), token);
        }
    });
    owner
        .control(|host| host.register_call_driver(device(), || {}))
        .unwrap()
        .unwrap();
    owner
        .start_loopback(
            bootstrap(),
            transport,
            MeetingCookies::new(cookies, endpoint),
        )
        .unwrap();

    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let state = successful(receive(read(&owner, None)).await);
        assert_eq!(state["supportsConversationCalls"], true);
        let source = state["version"].as_str().unwrap().split_once(':').unwrap().0;

        for (action, expected) in [("start", "notAuthorized"), ("join", "providerFailure"), ("start", "providerFailure")] {
            let id = uuid::Uuid::new_v4().to_string();
            assert_failure(receive(group_call(&owner, source, "space/one", &id, action)).await, expected);
            no_platform_call(&owner);
        }

        // Start an inactive huddle, adopt it on Start when already active, or
        // explicitly join the current opaque reference.
        for (conversation, action) in [
            ("space/one", "start"), ("space/one", "start"), ("space/one", "join"), ("dm/group", "join"),
        ] {
            let id = uuid::Uuid::new_v4().to_string();
            let pending = group_call(&owner, source, conversation, &id, action);
            let work = next(&owner).await;
            assert_eq!(work["conversation"], json!({"conversationID":conversation,"displayName":TITLE}));
            assert_eq!(work["url"], PUBLIC_LINK);
            assert_eq!(work["callID"], id);
            assert_eq!(work["resolution"]["token"], "fixture-group-token");
            let state = successful(receive(read(&owner, None)).await);
            assert!(state.get("meetingCall").is_none());
            assert_eq!(state["conversationCall"]["target"], work["conversation"]);
            assert!(!format!("{state}").contains("fixture-group-token"));
            report(&owner, json!({"ticket":work["ticket"],"kind":"progress","phase":"connected","muted":false,
                "title":"Ignored separate agenda title"}));
            report(&owner, json!({"ticket":work["ticket"],"kind":"outcome","command":work["command"],"accepted":true}));
            let connected = successful(receive(pending).await);
            assert_eq!(connected["conversationCall"]["phase"], "connected");
            assert_eq!(connected["conversationCall"]["target"]["displayName"], TITLE);
            assert_failure(receive(group_call(&owner, source, conversation, &id, "join")).await, "operationConflict");
            let stop = control(&owner, source, &id, "hangUp", None, "session");
            assert_eq!(next(&owner).await["kind"], "stop");
            report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
            assert_eq!(successful(receive(stop).await)["conversationCall"]["phase"], "ended");
        }
        for expected in ["providerFailure", "notAuthorized"] {
            let id = uuid::Uuid::new_v4().to_string();
            assert_failure(receive(group_call(&owner, source, "space/one", &id, "join")).await, expected);
            no_platform_call(&owner);
        }
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || {
        provider.join().unwrap();
        stream.join().unwrap();
    })
    .await
    .unwrap();
}

fn no_platform_call(owner: &EmbeddedHost) {
    assert!(
        owner
            .control(|host| host.next_call_work(&device()))
            .unwrap()
            .unwrap()
            .is_none()
    );
}

fn group_call(
    owner: &EmbeddedHost,
    source: &str,
    conversation: &str,
    call_id: &str,
    action: &str,
) -> PendingRequest {
    submit_control(
        owner,
        "group-call",
        "controlConversationCall",
        json!({"conversationID":conversation,"sourceID":source,"callID":call_id,"action":action}),
        context("session"),
    )
}

#[tokio::test]
async fn call_discovery_verifies_the_joined_address_and_drops_a_replaced_calls_roster() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let active = integration(1, 42);
        let replacement = integration(1, 43); // Same meeting code, different opaque call data.
        let ended = integration(3, 43);

        group_reply(&listener, "foreign", 2, &[&active]);
        group_reply(&listener, "one", 1, &[&active]);
        group_reply(&listener, "one", 2, &[&active, &replacement]);

        group_reply(&listener, "one", 2, &[&active]);
        roster(&listener, false);
        group_reply(&listener, "one", 2, &[&active]);

        group_reply(&listener, "one", 2, &[&active]);
        roster(&listener, false);
        group_reply(&listener, "one", 2, &[&replacement]);

        group_reply(&listener, "one", 2, &[&replacement]);
        roster(&listener, true);
        group_reply(&listener, "one", 2, &[&replacement]);

        group_reply(&listener, "one", 2, &[&replacement]);
        roster(&listener, false);
        group_reply(&listener, "one", 2, &[&ended]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        let capabilities = ready(&owner).await["capabilities"].clone();
        let flags = capabilities["extendedFlags"].as_array().unwrap();
        assert!(flags.contains(&json!("callDiscovery")));
        assert!(flags.contains(&json!("callHistory")));
        assert_failure(
            receive(availability(&owner, "foreign")).await,
            "providerFailure",
        );
        assert_failure(
            receive(availability(&owner, "invited")).await,
            "providerFailure",
        );
        let unavailable = successful(receive(availability(&owner, "ambiguous")).await);
        assert_eq!(unavailable["status"], "unavailable");
        assert!(unavailable.get("joinURL").is_none());

        let current = successful(receive(availability(&owner, "active")).await);
        assert_eq!(current["conversationID"], "space/one");
        assert_eq!(current["status"], "active");
        assert_eq!(current["reference"], "fixture");
        assert_eq!(current["joinURL"], MEET_URL);
        assert_eq!(current["participantsChangedAt"], "2026-09-21T14:13:20.000Z");
        assert_eq!(
            current["participants"],
            json!([{"memberID":"peer"}, {"displayName":"Guest"}, {}])
        );
        assert_eq!(current["totalParticipants"], 4);
        assert!(DateTime::parse_from_rfc3339(current["checkedAt"].as_str().unwrap()).is_ok());

        for (request, status) in [
            ("replacement", "active"),
            ("bad-roster", "active"),
            ("ended", "inactive"),
        ] {
            let result = successful(receive(availability(&owner, request)).await);
            assert_eq!(result["status"], status);
            assert!(result.get("participants").is_none());
            assert!(result.get("totalParticipants").is_none());
        }
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn availability(owner: &EmbeddedHost, request: &str) -> PendingRequest {
    submit_control(
        owner,
        request,
        "getCallAvailability",
        json!({"conversationID":"space/one"}),
        context("session"),
    )
}

fn group_reply(listener: &TcpListener, address: &str, state: u64, integrations: &[&[u8]]) {
    group_reply_scoped(
        listener,
        &group(address),
        &details_request("one"),
        4,
        state,
        integrations,
    );
}

pub(super) fn group_reply_scoped(
    listener: &TcpListener,
    address: &[u8],
    request: &[u8],
    kind: u64,
    state: u64,
    integrations: &[&[u8]],
) {
    let mut row = Vec::new();
    part(&mut row, 1, address);
    part(&mut row, 2, TITLE.as_bytes());
    number(&mut row, 33, kind);
    for integration in integrations {
        part(&mut row, 29, integration);
    }
    let mut response = Vec::new();
    part(&mut response, 1, &row);
    number(&mut response, 6, state);
    respond(listener, "get_group", AUTH, request, &response);
}

fn direct_group() -> Vec<u8> {
    dm_address("group")
}

pub(super) fn dm_address(raw: &str) -> Vec<u8> {
    let mut id = Vec::new();
    part(&mut id, 1, raw.as_bytes());
    let mut target = Vec::new();
    part(&mut target, 3, &id);
    target
}

fn direct_group_world_item() -> Vec<u8> {
    let mut item = Vec::new();
    part(&mut item, 1, &direct_group());
    part(&mut item, 2, &[8, 30]);
    number(&mut item, 19, 3);
    number(&mut item, 27, 1);
    item
}

fn integration(status: u64, unknown: u64) -> Vec<u8> {
    integration_with_reference(status, unknown, "fixture", MEET_URL)
}

fn integration_with_reference(status: u64, unknown: u64, reference: &str, url: &str) -> Vec<u8> {
    let mut meet = Vec::new();
    part(&mut meet, 1, reference.as_bytes());
    part(&mut meet, 2, url.as_bytes());
    number(&mut meet, 3, 1);
    let mut metadata = Vec::new();
    part(&mut metadata, 1, &meet);
    let mut timestamp = Vec::new();
    number(&mut timestamp, 1, 1_790_000_000);
    let mut call = Vec::new();
    part(&mut call, 1, &metadata);
    number(&mut call, 2, status);
    part(&mut call, 3, &timestamp);
    number(&mut call, 123, unknown);
    let mut envelope = Vec::new();
    number(&mut envelope, 1, 5);
    part(&mut envelope, 105, &call);
    envelope
}

fn roster(listener: &TcpListener, duplicate: bool) {
    let mut request = Vec::new();
    part(&mut request, 1, &group("one"));
    number(&mut request, 2, 1);
    part(&mut request, 100, HEADER);
    let mut user = Vec::new();
    part(&mut user, 1, b"peer");
    let mut guest = Vec::new();
    part(&mut guest, 1, b"Guest");
    let mut list = Vec::new();
    part(&mut list, 1, &user);
    if duplicate {
        part(&mut list, 1, &user);
    }
    number(&mut list, 2, 4);
    part(&mut list, 4, &guest);
    part(&mut list, 4, &[]);
    let mut response = Vec::new();
    part(&mut response, 1, &list);
    respond(listener, "get_call_data", AUTH, &request, &response);
}
