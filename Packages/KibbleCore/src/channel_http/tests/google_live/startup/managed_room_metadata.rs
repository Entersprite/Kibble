use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{address, details_request, group, row},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::{
    ReplyResult,
    host::runtime::{EmbeddedHost, PendingRequest},
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];

#[tokio::test]
async fn room_metadata_writes_preserve_replacement_fields_and_confirm_permission_diffs() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let start = Room {
            revision: 82,
            name: "Original",
            description: "Old text",
            emoji: "🌁",
            policies: before_rules(),
        };
        let renamed = Room {
            revision: 83,
            name: "Renamed",
            description: "Updated text",
            emoji: "👩‍💻",
            policies: start.policies.clone(),
        };

        view(&listener, &start);
        details(&listener, &start);
        let mut metadata = Vec::new();
        part(&mut metadata, 2, renamed.name.as_bytes());
        for field in [1, 4, 3] {
            number(&mut metadata, 4, field);
        }
        part(&mut metadata, 6, &avatar(renamed.emoji));
        part(&mut metadata, 7, &description(renamed.description));
        part(&mut metadata, 11, &group("one"));
        part(&mut metadata, 100, HEADER);
        respond(&listener, "update_group", AUTH, &metadata, &[18, 2, 8, 83]);
        view(&listener, &renamed);

        view(&listener, &renamed);
        details(&listener, &renamed);
        view(&listener, &renamed);
        details(&listener, &renamed);
        let mut permission = Vec::new();
        number(&mut permission, 4, 6);
        part(&mut permission, 8, &after_rules(true));
        part(&mut permission, 11, &group("one"));
        let mut header = HEADER.to_vec();
        let mut features = Vec::new();
        for field in [10, 37, 56, 64, 70] {
            number(&mut features, field, 2);
        }
        part(&mut header, 5, &features);
        part(&mut permission, 100, &header);
        respond(&listener, "update_group", AUTH, &permission, &[]);

        let open = Room {
            revision: 84,
            name: renamed.name,
            description: renamed.description,
            emoji: renamed.emoji,
            policies: after_rules(false),
        };
        view(&listener, &open);

        view(&listener, &open);
        let mut identity = Vec::new();
        part(&mut identity, 2, b"Unconfirmed");
        number(&mut identity, 4, 1);
        part(&mut identity, 11, &group("one"));
        part(&mut identity, 100, HEADER);
        let mut foreign_group = Vec::new();
        part(&mut foreign_group, 1, &group("foreign"));
        let mut wrong = Vec::new();
        part(&mut wrong, 1, &foreign_group);
        respond(&listener, "update_group", AUTH, &identity, &wrong);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });

    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(18), async {
        assert_eq!(ready(&owner).await["capabilities"]["canReadConversationDetails"], true);
        let metadata = json!({"type":"details","details":{
            "name":"Renamed","description":"Updated text","emoji":"👩‍💻"
        }});
        let confirmed = successful(receive(edit(&owner, "rename", "82", metadata.clone())).await);
        assert_eq!(confirmed["isConfirmed"], true);
        assert_eq!(confirmed["details"]["conversation"]["title"], "Renamed");
        assert_eq!(confirmed["details"]["description"], "Updated text");
        assert_eq!(confirmed["details"]["guidelines"], "Original guidelines");
        assert_eq!(confirmed["details"]["settings"]["emoji"], "👩‍💻");
        assert_eq!(successful(receive(edit(&owner, "rename", "82", metadata)).await), confirmed);

        let invalid_rules = json!({"type":"settings","settings":{"permissions":{
            "viewMembers":{"type":"owners"}
        }}});
        assert!(matches!(
            receive(edit(&owner, "visibility-conflict", "83", invalid_rules)).await,
            ReplyResult::Failure { code, details: Some(details) }
                if code == "providerFailure" && details["message"].as_str().unwrap().contains("manage members")
        ));

        let patch = json!({"type":"settings","settings":{
            "access":{"type":"open"},"requestToJoin":false,
            "permissions":{"viewMembers":{"type":"organization"},"manageMembers":{"type":"managers"}}
        }});
        let changed = successful(receive(edit(&owner, "access", "83", patch.clone())).await);
        assert_eq!(changed["details"]["revision"], "84");
        assert_eq!(changed["details"]["access"]["type"], "open");
        assert_eq!(changed["details"]["settings"]["requestToJoin"], false);
        let rules = changed["details"]["settings"]["permissions"].as_array().unwrap();
        assert_eq!(rules[0]["id"], "viewMembers");
        assert_eq!(rules[0]["audience"]["type"], "organization");
        assert_eq!(rules[1]["id"], "manageMembers");
        assert_eq!(rules[1]["audience"]["type"], "managers");
        assert_eq!(successful(receive(edit(&owner, "access", "83", patch)).await), changed);

        let mutation = json!({"type":"identity","name":"Unconfirmed"});
        assert_failure(receive(edit(&owner, "wrong-target", "84", mutation.clone())).await, "operationUnknown");
        assert_failure(receive(edit(&owner, "wrong-target", "84", mutation)).await, "operationUnknown");
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn edit(owner: &EmbeddedHost, id: &str, revision: &str, mutation: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "mutateConversation",
        json!({
            "operationID":id,"conversationID":"space/one","expectedRevision":revision,"mutation":mutation
        }),
        context("session"),
    )
}

struct Room<'a> {
    revision: u64,
    name: &'a str,
    description: &'a str,
    emoji: &'a str,
    policies: Vec<u8>,
}

fn view(listener: &TcpListener, room: &Room<'_>) {
    details(listener, room);
    let owner = address("self", "one", 0);
    let mut input = Vec::new();
    part(&mut input, 1, &owner);
    part(&mut input, 100, HEADER);
    let mut capabilities = Vec::new();
    part(&mut capabilities, 1, &owner);
    for grant in [3, 6, 8] {
        number(&mut capabilities, 2, grant);
    }
    let mut explicit = Vec::new();
    for grant in [25, 65, 67, 68] {
        number(&mut explicit, grant, 1);
    }
    part(&mut capabilities, 3, &explicit);
    let mut response = Vec::new();
    part(&mut response, 1, &capabilities);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &input,
        &response,
    );
    let mut input = Vec::new();
    part(&mut input, 2, &owner);
    part(&mut input, 100, HEADER);
    let mut response = Vec::new();
    part(&mut response, 2, &row("self", "one", 0, 2, 3));
    respond(listener, "get_membership", AUTH, &input, &response);
}

fn details(listener: &TcpListener, room: &Room<'_>) {
    let mut metadata = Vec::new();
    part(&mut metadata, 1, &group("one"));
    part(&mut metadata, 2, room.name.as_bytes());
    number(&mut metadata, 13, room.revision);
    part(&mut metadata, 30, &avatar(room.emoji));
    number(&mut metadata, 33, 4);
    part(&mut metadata, 37, &description(room.description));
    part(&mut metadata, 48, &room.policies);
    let mut response = Vec::new();
    part(&mut response, 1, &metadata);
    number(&mut response, 6, 2);
    part(&mut response, 13, &org(b"Original display"));
    respond(
        listener,
        "get_group",
        AUTH,
        &details_request("one"),
        &response,
    );
}

fn avatar(emoji: &str) -> Vec<u8> {
    let mut face = Vec::new();
    part(&mut face, 1, emoji.as_bytes());
    let mut avatar = Vec::new();
    part(&mut avatar, 1, &face);
    number(&mut avatar, 9, 7);
    avatar
}

fn description(text: &str) -> Vec<u8> {
    let mut details = Vec::new();
    part(&mut details, 1, text.as_bytes());
    part(&mut details, 2, b"Original guidelines");
    part(&mut details, 9, b"opaque-detail");
    details
}

fn org(name: &[u8]) -> Vec<u8> {
    let mut id = Vec::new();
    part(&mut id, 1, b"org");
    let mut audience = Vec::new();
    part(&mut audience, 1, name);
    part(&mut audience, 2, &id);
    number(&mut audience, 4, 1);
    audience
}

fn rule(
    output: &mut Vec<u8>,
    number_value: u64,
    roles: &[(u32, u64)],
    audiences: Option<&[Vec<u8>]>,
    opaque: bool,
) {
    let mut rule = Vec::new();
    number(&mut rule, 1, number_value);
    let mut body = Vec::new();
    for &(field, enabled) in roles {
        number(&mut body, field, enabled);
    }
    part(&mut rule, 2, &body);
    if let Some(values) = audiences {
        let mut body = Vec::new();
        for value in values {
            part(&mut body, 1, value);
        }
        part(&mut rule, 3, &body);
    }
    if opaque {
        number(&mut rule, 9, 7);
    }
    part(output, 1, &rule);
}

fn before_rules() -> Vec<u8> {
    let mut policies = Vec::new();
    rule(
        &mut policies,
        23,
        &[(1, 1), (2, 1), (5, 1), (6, 1)],
        None,
        true,
    );
    rule(&mut policies, 9, &[(1, 1), (2, 1), (6, 1)], None, false);
    rule(
        &mut policies,
        22,
        &[(6, 1)],
        Some(&[org(b"Original display")]),
        false,
    );
    rule(
        &mut policies,
        24,
        &[(1, 1)],
        Some(&[org(b"Original display")]),
        false,
    );
    rule(&mut policies, 25, &[(1, 1)], None, false);
    rule(&mut policies, 99, &[(1, 1)], None, false);
    policies
}

fn after_rules(request: bool) -> Vec<u8> {
    let mut policies = Vec::new();
    let organization = [org(if request {
        b"Original display"
    } else {
        b"Normalized title"
    })];
    if request {
        rule(
            &mut policies,
            23,
            &[(1, 1), (2, 1), (3, 0), (5, 1), (6, 1)],
            Some(&organization),
            true,
        );
        rule(
            &mut policies,
            9,
            &[(1, 1), (2, 0), (3, 0), (6, 1)],
            None,
            false,
        );
        rule(
            &mut policies,
            22,
            &[(1, 0), (2, 0), (3, 0), (5, 0), (6, 0)],
            Some(&[]),
            false,
        );
        rule(
            &mut policies,
            25,
            &[(1, 0), (2, 0), (3, 1), (6, 0)],
            Some(&organization),
            false,
        );
    } else {
        rule(
            &mut policies,
            23,
            &[(1, 1), (2, 1), (5, 1), (6, 1)],
            Some(&organization),
            false,
        );
        rule(&mut policies, 9, &[(1, 1), (6, 1)], None, false);
        rule(&mut policies, 22, &[], None, false);
        rule(&mut policies, 25, &[(3, 1)], Some(&organization), false);
    }
    rule(
        &mut policies,
        24,
        &[(1, 1), (2, 1), (3, 1), (6, 1)],
        Some(&organization),
        false,
    );
    if !request {
        rule(&mut policies, 99, &[(1, 1)], None, false);
    }
    policies
}
