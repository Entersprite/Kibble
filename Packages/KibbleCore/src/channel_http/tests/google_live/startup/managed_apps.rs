use super::{
    managed_batch::{BatchCookies, batch, batch_context},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{address, details_request, group, member, row},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const CUTOFF: u64 = 1_790_000_000_123_456;

#[tokio::test]
async fn app_integration_verifies_typed_membership_and_restores_only_the_addressed_bot_dm() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        let space = group("one");
        let installed = || membership(&space, "installed", 1, 2);
        view(&listener);
        batch_reply(
            &listener,
            "yVxlUd",
            json!([["space/one", "one", 2]]),
            json!([]),
        );
        roster(
            &listener,
            &space,
            None,
            &[membership(&space, "human", 0, 2)],
            Some("next"),
        );
        roster(&listener, &space, Some("next"), &[installed()], None);
        profile(&listener, "installed", 1);

        view(&listener);
        roster(&listener, &space, None, &[installed()], None);
        let new = web_user("build", 1);
        batch_reply(
            &listener,
            "wxhTDd",
            json!(["build", null, null, null, null, [1]]),
            json!([[
                web_user("installed", 1),
                new.clone(),
                new,
                web_user("human", 0)
            ]]),
        );

        view(&listener);
        profile(&listener, "build", 1);
        add(&listener, &space, "build");
        view(&listener);
        view(&listener);
        profile(&listener, "human", 0);

        view(&listener);
        roster(
            &listener,
            &space,
            None,
            &[installed(), membership(&space, "build", 1, 1)],
            None,
        );
        remove(&listener, &space, "build");
        view(&listener);

        view(&listener);
        roster(&listener, &space, None, &[installed()], None);
        let pair = dm("pair");
        create_dm(&listener, &pair, "installed");
        roster(
            &listener,
            &pair,
            None,
            &[membership(&pair, "installed", 1, 2)],
            None,
        );
        profile(&listener, "installed", 1);
        reveal(&listener, &pair);

        view(&listener);
        roster(&listener, &space, None, &[installed()], None);
        let wrong = dm("wrong");
        create_dm(&listener, &wrong, "installed");
        roster(
            &listener,
            &wrong,
            None,
            &[membership(&wrong, "other", 1, 2)],
            None,
        );
        profile(&listener, "other", 1);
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

    time::timeout(Duration::from_secs(18), async {
        assert!(
            ready(&owner).await["capabilities"]["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("conversationApps"))
        );
        let list = successful(
            receive(request(
                &owner,
                "list",
                "getConversationIntegrations",
                json!({"conversationID":"space/one"}),
            ))
            .await,
        );
        assert_eq!(list["canAddApps"], true);
        assert_eq!(
            list["apps"],
            json!([{
                "member":{"id":"installed","kind":"app","displayName":"Fixture app"},
                "description":"Works in chat","allowedActions":["removeApp","message"]
            }])
        );
        let search = successful(
            receive(request(
                &owner,
                "search",
                "searchConversationApps",
                json!({"conversationID":"space/one","query":"build"}),
            ))
            .await,
        );
        assert_eq!(
            search,
            json!([{"member":{"id":"build","kind":"app","displayName":"Build App"},
            "description":"Description","allowedActions":["addApp"]}])
        );
        let added = successful(receive(edit(&owner, "add", "addApp", "build")).await);
        assert_eq!(added["isConfirmed"], true);
        assert_eq!(
            successful(receive(edit(&owner, "add", "addApp", "build")).await),
            added
        );
        assert_failure(
            receive(edit(&owner, "human", "addApp", "human")).await,
            "unsupportedOperation",
        );
        let removed = successful(receive(edit(&owner, "remove", "removeApp", "build")).await);
        assert_eq!(removed["isConfirmed"], true);

        let stream = live(&owner);
        let conversation = successful(receive(open(&owner, "app-dm")).await);
        assert_eq!(conversation["id"], "dm/pair");
        assert_eq!(conversation["kind"], "appDirectMessage");
        assert_eq!(conversation["members"], json!(["self", "installed"]));
        assert_eq!(conversation["historyClearedBefore"], date(CUTOFF as i64));
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert!(
            events.iter().any(|event| event["type"] == "membersResolved"
                && event["members"][0]["id"] == "installed")
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "conversationUpdated"
                    && event["conversation"] == conversation)
        );
        assert_eq!(
            successful(receive(open(&owner, "app-dm")).await),
            conversation
        );
        assert_failure(
            receive(open(&owner, "foreign-recipient")).await,
            "operationUnknown",
        );
        assert_failure(
            receive(open(&owner, "foreign-recipient")).await,
            "operationUnknown",
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn request(owner: &EmbeddedHost, id: &str, operation: &str, value: Value) -> PendingRequest {
    submit_control(owner, id, operation, value, context("session"))
}

fn edit(owner: &EmbeddedHost, id: &str, action: &str, app: &str) -> PendingRequest {
    request(
        owner,
        id,
        "mutateConversation",
        json!({
            "conversationID":"space/one","operationID":id,"expectedRevision":"82",
            "mutation":{"type":action,"member":app}
        }),
    )
}

fn open(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    request(
        owner,
        id,
        "openConversationApp",
        json!({"conversationID":"space/one","operationID":id,"appID":"installed"}),
    )
}

fn view(listener: &TcpListener) {
    let mut details = Vec::new();
    part(&mut details, 1, &group("one"));
    number(&mut details, 13, 82);
    number(&mut details, 33, 4);
    let mut result = Vec::new();
    part(&mut result, 1, &details);
    number(&mut result, 6, 2);
    respond(
        listener,
        "get_group",
        AUTH,
        &details_request("one"),
        &result,
    );
    let owner = address("self", "one", 0);
    let mut request = Vec::new();
    part(&mut request, 1, &owner);
    part(&mut request, 100, HEADER);
    let mut caps = Vec::new();
    part(&mut caps, 1, &owner);
    number(&mut caps, 2, 21);
    number(&mut caps, 2, 33);
    let mut result = Vec::new();
    part(&mut result, 1, &caps);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &request,
        &result,
    );
    let mut request = Vec::new();
    part(&mut request, 2, &owner);
    part(&mut request, 100, HEADER);
    let mut result = Vec::new();
    part(&mut result, 2, &row("self", "one", 0, 2, 3));
    respond(listener, "get_membership", AUTH, &request, &result);
}

fn membership(group: &[u8], id: &str, kind: u64, state: u64) -> Vec<u8> {
    let mut address = Vec::new();
    part(&mut address, 1, &member(id, kind));
    part(&mut address, 3, group);
    let mut row = Vec::new();
    part(&mut row, 1, &address);
    number(&mut row, 3, state);
    row
}

fn roster(
    listener: &TcpListener,
    group: &[u8],
    token: Option<&str>,
    rows: &[Vec<u8>],
    next: Option<&str>,
) {
    let mut request = vec![16, 4, 16, 5];
    if let Some(token) = token {
        part(&mut request, 4, token.as_bytes());
    }
    part(&mut request, 5, group);
    number(&mut request, 7, 2);
    part(&mut request, 100, HEADER);
    let mut response = Vec::new();
    for row in rows {
        part(&mut response, 1, row);
    }
    if let Some(next) = next {
        part(&mut response, 3, next.as_bytes());
    }
    respond(listener, "list_members", AUTH, &request, &response);
}

fn profile(listener: &TcpListener, id: &str, kind: u64) {
    let mut request = Vec::new();
    part(&mut request, 1, &member(id, 1));
    part(&mut request, 100, HEADER);
    let mut user = member(id, kind);
    part(&mut user, 2, b"Fixture app");
    let mut bot = Vec::new();
    part(&mut bot, 2, b"Works in chat");
    part(&mut user, 9, &bot);
    let mut wrapped = Vec::new();
    part(&mut wrapped, 1, &user);
    let mut response = Vec::new();
    part(&mut response, 1, &wrapped);
    respond(listener, "get_members", AUTH, &request, &response);
}

fn add(listener: &TcpListener, group: &[u8], id: &str) {
    let mut request = Vec::new();
    part(&mut request, 2, &member(id, 1));
    part(&mut request, 4, group);
    part(&mut request, 100, HEADER);
    let mut result = Vec::new();
    part(&mut result, 1, &membership(group, id, 1, 1));
    let mut response = Vec::new();
    part(&mut response, 2, &result);
    respond(listener, "create_membership", AUTH, &request, &response);
}

fn remove(listener: &TcpListener, group: &[u8], id: &str) {
    let mut request = Vec::new();
    let app = member(id, 1);
    part(&mut request, 1, &app);
    part(&mut request, 2, group);
    part(&mut request, 100, HEADER);
    let mut result = Vec::new();
    part(&mut result, 1, &app);
    let mut response = Vec::new();
    part(&mut response, 1, &result);
    respond(listener, "remove_memberships", AUTH, &request, &response);
}

fn dm(id: &str) -> Vec<u8> {
    let mut raw = Vec::new();
    part(&mut raw, 1, id.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 3, &raw);
    group
}

fn create_dm(listener: &TcpListener, dm: &[u8], id: &str) {
    let mut request = member(id, 1);
    part(&mut request, 100, HEADER);
    let mut group = Vec::new();
    part(&mut group, 1, dm);
    number(&mut group, 33, 2);
    let mut response = Vec::new();
    part(&mut response, 1, &group);
    respond(listener, "create_bot_dm", AUTH, &request, &response);
}

fn reveal(listener: &TcpListener, group: &[u8]) {
    let mut request = Vec::new();
    part(&mut request, 1, group);
    number(&mut request, 2, 0);
    part(&mut request, 100, HEADER);
    let mut visibility = Vec::new();
    number(&mut visibility, 14, CUTOFF);
    let mut response = Vec::new();
    part(&mut response, 1, &visibility);
    respond(listener, "hide_group", AUTH, &request, &response);
}

fn web_user(id: &str, kind: i32) -> Value {
    json!([
        null,
        "Build App",
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        [format!("users/{id}"), id, kind],
        [null, "Description"]
    ])
}

fn batch_reply(listener: &TcpListener, rpc: &str, input: Value, output: Value) {
    let (mut socket, _) = batch(listener, "BATCH=initial", rpc, "/app", input);
    let text = format!(
        ")]}}'\n{}\n",
        json!([["wrb.fr", rpc, serde_json::to_string(&output).unwrap()]])
    );
    reply(socket.get_mut(), text.as_bytes(), "");
}
