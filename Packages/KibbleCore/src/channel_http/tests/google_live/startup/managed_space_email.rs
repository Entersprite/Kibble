use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{address, details_request, group, row},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const EMAIL: &str = "room@fixture.invalid";
const TARGET: &str = "mail";

#[tokio::test]
async fn space_email_keeps_address_queries_ephemeral_and_confirms_each_write() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item(TARGET, 30, false)]);

        view(&listener, true);
        list(&listener, TARGET, &[], true);
        view(&listener, false);

        view(&listener, true);
        list(&listener, TARGET, &[], true);
        respond(
            &listener,
            "generate_space_email",
            AUTH,
            &email_query(),
            &email_list(TARGET, &[1], false),
        );
        list(&listener, TARGET, &[1], false);
        view(&listener, true);

        view(&listener, true);
        list(&listener, TARGET, &[1], true);

        view(&listener, true);
        list(&listener, TARGET, &[1], false);
        delivery(&listener, 2);
        list(&listener, TARGET, &[2], false);
        view(&listener, true);

        view(&listener, true);
        list(&listener, "foreign", &[2], false);
        view(&listener, true);
        list(&listener, TARGET, &[1, 2], false);

        view(&listener, true);
        list(&listener, TARGET, &[2], false);
        delivery(&listener, 1);
        list(&listener, TARGET, &[2], false);

        view(&listener, true);
        list(&listener, TARGET, &[99], false);
        view(&listener, true);
        list(&listener, TARGET, &[99], false);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });

    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        let account = ready(&owner).await;
        assert!(
            account["capabilities"]["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("conversationEmail"))
        );
        assert_eq!(
            successful(receive(query(&owner, "before")).await),
            json!({
                "address":null, "deliveryEnabled":null, "canGenerate":true,
                "canChangeDelivery":false, "canDelete":false
            })
        );
        assert_failure(
            receive(edit(&owner, "delete", json!({"type":"deleteEmail"}))).await,
            "unsupportedOperation",
        );
        let generate = json!({"type":"generateEmail"});
        assert_failure(
            receive(edit(&owner, "denied", generate.clone())).await,
            "notAuthorized",
        );
        let created = successful(receive(edit(&owner, "generate", generate.clone())).await);
        assert_eq!(created["isConfirmed"], true);
        assert!(!serde_json::to_string(&created).unwrap().contains(EMAIL));
        assert_eq!(
            successful(receive(edit(&owner, "generate", generate)).await),
            created
        );
        assert_eq!(
            successful(receive(query(&owner, "generated")).await),
            json!({
                "address":EMAIL, "deliveryEnabled":false, "canGenerate":false,
                "canChangeDelivery":true, "canDelete":false
            })
        );
        let enable = json!({"type":"setEmailDelivery","enabled":true});
        let enabled = successful(receive(edit(&owner, "enable", enable.clone())).await);
        assert_eq!(enabled["isConfirmed"], true);
        assert!(!serde_json::to_string(&enabled).unwrap().contains(EMAIL));
        assert_eq!(
            successful(receive(edit(&owner, "enable", enable)).await),
            enabled
        );
        assert_failure(
            receive(query(&owner, "wrong-group")).await,
            "providerFailure",
        );
        assert_failure(receive(query(&owner, "duplicate")).await, "providerFailure");

        let disable = json!({"type":"setEmailDelivery","enabled":false});
        assert_failure(
            receive(edit(&owner, "unconfirmed", disable.clone())).await,
            "operationUnknown",
        );
        assert_failure(
            receive(edit(&owner, "unconfirmed", disable.clone())).await,
            "operationUnknown",
        );
        let unknown = successful(receive(query(&owner, "unknown-setting")).await);
        assert_eq!(unknown["address"], EMAIL);
        assert!(unknown["deliveryEnabled"].is_null());
        assert_failure(
            receive(edit(&owner, "unsupported-setting", disable)).await,
            "unsupportedOperation",
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn query(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    submit_control(
        owner,
        id,
        "getConversationEmail",
        json!({"conversationID":"space/mail"}),
        context("session"),
    )
}

fn edit(owner: &EmbeddedHost, id: &str, change: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "mutateConversation",
        json!({
            "operationID":id,"conversationID":"space/mail","expectedRevision":"82","mutation":change
        }),
        context("session"),
    )
}

fn view(listener: &TcpListener, can_generate: bool) {
    let mut metadata = Vec::new();
    part(&mut metadata, 1, &group(TARGET));
    part(&mut metadata, 2, b"Fixture room");
    number(&mut metadata, 13, 82);
    number(&mut metadata, 33, 4);
    let mut response = Vec::new();
    part(&mut response, 1, &metadata);
    number(&mut response, 6, 2);
    respond(
        listener,
        "get_group",
        AUTH,
        &details_request(TARGET),
        &response,
    );

    let owner = address("self", TARGET, 0);
    let mut request = Vec::new();
    part(&mut request, 1, &owner);
    part(&mut request, 100, HEADER);
    let mut grants = Vec::new();
    part(&mut grants, 1, &owner);
    if can_generate {
        number(&mut grants, 2, 46);
    }
    number(&mut grants, 2, 48);
    let mut response = Vec::new();
    part(&mut response, 1, &grants);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &request,
        &response,
    );

    let mut request = Vec::new();
    part(&mut request, 2, &owner);
    part(&mut request, 100, HEADER);
    let mut response = Vec::new();
    part(&mut response, 2, &row("self", TARGET, 0, 2, 3));
    respond(listener, "get_membership", AUTH, &request, &response);
}

fn delivery(listener: &TcpListener, setting: u64) {
    let mut request = Vec::new();
    part(&mut request, 1, HEADER);
    part(&mut request, 2, &group(TARGET));
    part(&mut request, 3, EMAIL.as_bytes());
    part(&mut request, 4, &email_details(setting));
    let mut mask = Vec::new();
    part(
        &mut mask,
        1,
        b"emailable_space_details.email_delivery_setting",
    );
    part(&mut request, 5, &mask);
    let mut response = Vec::new();
    part(&mut response, 1, &email_details(setting));
    respond(
        listener,
        "update_emailable_space_details",
        AUTH,
        &request,
        &response,
    );
}

fn email_query() -> Vec<u8> {
    let mut request = Vec::new();
    part(&mut request, 1, &group(TARGET));
    part(&mut request, 100, HEADER);
    request
}

fn email_details(setting: u64) -> Vec<u8> {
    let mut details = Vec::new();
    part(&mut details, 1, EMAIL.as_bytes());
    part(&mut details, 2, b"Original label");
    number(&mut details, 3, setting);
    part(&mut details, 9, b"opaque");
    details
}

fn email_list(id: &str, settings: &[u64], can_generate: bool) -> Vec<u8> {
    let mut output = Vec::new();
    part(&mut output, 1, &group(id));
    for setting in settings {
        part(&mut output, 2, &email_details(*setting));
    }
    if can_generate {
        number(&mut output, 3, 1);
    }
    output
}

fn list(listener: &TcpListener, id: &str, settings: &[u64], can_generate: bool) {
    respond(
        listener,
        "list_emailable_space_details",
        AUTH,
        &email_query(),
        &email_list(id, settings, can_generate),
    )
}
