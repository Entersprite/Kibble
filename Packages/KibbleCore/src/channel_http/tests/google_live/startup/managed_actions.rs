use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const MAIN_HEAD: u64 = 1_790_000_000_112_222;

#[tokio::test]
async fn conversation_actions_require_fresh_scope_and_confirmed_targets() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut room = world_item("one", 30, false);
        number(&mut room, 3, MAIN_HEAD - 50);
        let hide = world_item("hide", 30, false);
        let leave = world_item("leave", 30, false);
        let blocked = world_item("block", 30, false);
        let peer = direct("peer", "peer-person");
        let alias = direct("alias", "peer-person");
        let other = direct("other", "other-person");
        let seed = [
            room.clone(),
            hide.clone(),
            leave.clone(),
            blocked.clone(),
            peer.clone(),
            alias.clone(),
            other,
        ];
        let mut poll = boot(&listener, true, &seed);
        opened.send(()).unwrap();

        // Partial absence and contradictory duplicate rows never authorize a write.
        world(&listener, core::slice::from_ref(&hide));
        world(&listener, &[room.clone(), room.clone()]);
        world(&listener, &[room]);
        respond(
            &listener,
            "set_mark_as_unread_timestamp",
            AUTH,
            &request(group("one", false), 1, &[(2, MAIN_HEAD - 51)]),
            &[10, 0],
        );

        world(&listener, &[hide]);
        let mut hide_state = Vec::new();
        number(&mut hide_state, 9, MAIN_HEAD + 500);
        let mut hidden = Vec::new();
        part(&mut hidden, 1, &hide_state);
        respond(
            &listener,
            "hide_group",
            AUTH,
            &request(group("hide", false), 1, &[(2, 1)]),
            &hidden,
        );

        world(&listener, &[peer, alias]);
        respond(
            &listener,
            "block_entity",
            AUTH,
            &request(user("peer-person"), 1, &[(3, 1), (4, 0)]),
            &[18, 2, 8, 15],
        );
        world(&listener, &[blocked]);
        respond(
            &listener,
            "block_entity",
            AUTH,
            &request(group("block", false), 2, &[(3, 1), (4, 0)]),
            &[18, 2, 8, 15],
        );

        let role = membership("self", "leave", 4);
        for has_other_owner in [false, true] {
            world(&listener, core::slice::from_ref(&leave));
            let mut member_request = Vec::new();
            part(&mut member_request, 2, &membership_id("self", "leave"));
            part(&mut member_request, 100, HEADER);
            let mut current_role = Vec::new();
            part(&mut current_role, 2, &role);
            respond(
                &listener,
                "get_membership",
                AUTH,
                &member_request,
                &current_role,
            );
            let roster = membership_page(
                core::slice::from_ref(&role),
                has_other_owner.then_some("more"),
            );
            respond(
                &listener,
                "list_members",
                AUTH,
                &list_request(None),
                &roster,
            );
            if has_other_owner {
                let next = membership_page(&[membership("next-owner", "leave", 4)], None);
                respond(
                    &listener,
                    "list_members",
                    AUTH,
                    &list_request(Some("more")),
                    &next,
                );
            }
        }
        let mut remove = Vec::new();
        part(&mut remove, 1, &member("self"));
        part(&mut remove, 2, &group("leave", false));
        part(&mut remove, 100, HEADER);
        let mut row = Vec::new();
        part(&mut row, 1, &member("self"));
        number(&mut row, 2, 0);
        let mut response = Vec::new();
        part(&mut response, 1, &row);
        respond(&listener, "remove_memberships", AUTH, &remove, &response);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        ready.await.unwrap();
        loop {
            let bytes = owner.control(|host| host.account_snapshot(
                br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#,
                TRUSTED, now(),
            )).unwrap().unwrap();
            let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
            if snapshot["accounts"][0]["isReady"] == true {
                let capabilities = &snapshot["accounts"][0]["capabilities"];
                for key in ["canMarkUnread", "canHideConversations", "canBlockConversations", "canLeaveConversations"] { assert_eq!(capabilities[key], true); }
                assert_ne!(capabilities["canDeleteConversations"], true);
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let stream = live(&owner);
        assert_failure(receive(send(&owner, "delete", "dm/other", "delete")).await, "unsupportedOperation");
        assert_failure(receive(send(&owner, "absent", "space/one", "hide")).await, "unsupportedOperation");
        assert_failure(receive(send(&owner, "ambiguous", "space/one", "hide")).await, "unsupportedOperation");
        successful(receive(send(&owner, "unread", "space/one", "markUnread")).await);
        successful(receive(send(&owner, "hide", "space/hide", "hide")).await);
        let receipt = successful(receive(send(&owner, "block-person", "dm/peer", "block")).await);
        assert_eq!(successful(receive(send(&owner, "block-person", "dm/peer", "block")).await), receipt);
        successful(receive(send(&owner, "block-room", "space/block", "block")).await);
        assert_failure(receive(send(&owner, "leave", "space/leave", "leave")).await, "unsupportedOperation");
        successful(receive(send(&owner, "leave", "space/leave", "leave")).await);

        let mut events = Vec::new();
        collect(&stream, &mut events);
        let unread: Vec<_> = events.iter().filter(|event| event["type"] == "conversationUnreadMarkChanged").collect();
        assert_eq!(unread, [&json!({"type":"conversationUnreadMarkChanged","conversationID":"space/one","at":date(MAIN_HEAD as i64 - 51)})]);
        let removed: Vec<_> = events.iter().filter(|event| event["type"] == "conversationRemoved").map(|event| {
            assert!(event.get("historyBefore").is_none());
            event["conversationID"].as_str().unwrap()
        }).collect();
        assert_eq!(removed, ["space/hide", "dm/alias", "dm/peer", "space/block", "space/leave"]);
        let after = live(&owner);
        let page = EventPage::decode(&after.initial_page).unwrap();
        let snapshot: Vec<Value> = serde_json::from_str(page.snapshot.unwrap().get()).unwrap();
        let rows = snapshot.iter().find(|event| event["type"] == "conversationsChanged").unwrap();
        let survivors: std::collections::BTreeSet<_> = rows["conversations"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(survivors, ["dm/other", "space/one"].into());
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn send(owner: &EmbeddedHost, id: &str, conversation: &str, action: &str) -> PendingRequest {
    submit_control(
        owner,
        id,
        "sendCommand",
        json!({"operationID":id, "command":{
            "type":"conversationAction","conversationID":conversation,"action":action
        }}),
        context("session"),
    )
}

fn world(listener: &TcpListener, items: &[Vec<u8>]) {
    respond(
        listener,
        "paginated_world",
        AUTH,
        WORLD_REQUEST,
        &directory_page(20, items),
    );
}

fn user(id: &str) -> Vec<u8> {
    let mut user = Vec::new();
    part(&mut user, 1, id.as_bytes());
    user
}

fn member(id: &str) -> Vec<u8> {
    let mut member = Vec::new();
    part(&mut member, 1, &user(id));
    member
}

fn group(id: &str, direct: bool) -> Vec<u8> {
    let mut group = Vec::new();
    part(&mut group, if direct { 3 } else { 1 }, &user(id));
    group
}

fn direct(id: &str, other: &str) -> Vec<u8> {
    let mut item = Vec::new();
    part(&mut item, 1, &group(id, true));
    part(&mut item, 2, &[8, 7]);
    let mut roster = Vec::new();
    part(&mut roster, 1, &user("self"));
    part(&mut roster, 1, &user(other));
    part(&mut item, 6, &roster);
    number(&mut item, 19, 1);
    item
}

fn request(address: Vec<u8>, field: u32, values: &[(u32, u64)]) -> Vec<u8> {
    let mut result = Vec::new();
    part(&mut result, field, &address);
    for &(field, value) in values {
        number(&mut result, field, value);
    }
    part(&mut result, 100, HEADER);
    result
}

fn membership_id(id: &str, room: &str) -> Vec<u8> {
    let mut address = Vec::new();
    part(&mut address, 1, &member(id));
    part(&mut address, 3, &group(room, false));
    address
}

fn membership(id: &str, room: &str, role: u64) -> Vec<u8> {
    let mut row = Vec::new();
    part(&mut row, 1, &membership_id(id, room));
    number(&mut row, 3, 2);
    number(&mut row, 5, role);
    row
}

fn membership_page(rows: &[Vec<u8>], cursor: Option<&str>) -> Vec<u8> {
    let mut page = Vec::new();
    for row in rows {
        part(&mut page, 1, row);
    }
    if let Some(cursor) = cursor {
        part(&mut page, 3, cursor.as_bytes());
    }
    page
}

fn list_request(cursor: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    number(&mut body, 2, 4);
    number(&mut body, 2, 5);
    if let Some(cursor) = cursor {
        part(&mut body, 4, cursor.as_bytes());
    }
    part(&mut body, 5, &group("leave", false));
    number(&mut body, 7, 1);
    part(&mut body, 100, HEADER);
    body
}
