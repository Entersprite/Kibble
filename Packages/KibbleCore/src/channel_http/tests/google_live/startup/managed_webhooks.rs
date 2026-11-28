use super::{
    managed_batch::{BatchCookies, batch, batch_context},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{address, details_request, group, row},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::{
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::MediaProjection,
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const URL: &str = "https://example.invalid/hook?key=fixture-delivery";
const TOKEN: &str = "fixture-private-token";
const AVATAR: &str = "https://images.example/hook.png";
const ROOM: &str = "one";

#[tokio::test]
async fn webhook_management_keeps_credentials_transient_and_confirms_writes_once() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item(ROOM, 30, false)]);
        let before = hook(ROOM, "first", "Builds", Some(AVATAR));
        view(&listener, true);
        list(&listener, json!([[before.clone()]]));
        let mut request = vec![16, 4, 16, 5];
        part(&mut request, 5, &group(ROOM));
        number(&mut request, 7, 2);
        part(&mut request, 100, HEADER);
        respond(&listener, "list_members", AUTH, &request, &[]);
        view(&listener, true);
        list(&listener, json!([[before]]));
        view(&listener, false);
        view(&listener, true);
        list(
            &listener,
            json!([[hook("foreign", "first", "Invalid", Some(""))]]),
        );
        view(&listener, true);

        let group = web_group(ROOM);
        view(&listener, true);
        rpc(
            &listener,
            "yljFfb",
            json!([group, "Deploys", AVATAR, null, AVATAR]),
            json!([hook(ROOM, "new", "Deploys", Some(AVATAR))]),
        );
        view(&listener, true);

        view(&listener, true);
        list(
            &listener,
            json!([[hook(ROOM, "new", "Deploys", Some(AVATAR))]]),
        );
        let reference = json!([group, "new"]);
        rpc(
            &listener,
            "W7SEjd",
            json!([reference, "Releases", "", null, ""]),
            json!([hook(ROOM, "new", "Releases", Some(""))]),
        );
        view(&listener, true);

        view(&listener, true);
        list(
            &listener,
            json!([[hook(ROOM, "new", "Releases", Some(""))]]),
        );
        rpc(&listener, "ITXKid", json!([reference]), json!([]));
        list(&listener, json!([]));
        view(&listener, true);

        view(&listener, true);
        rpc(
            &listener,
            "yljFfb",
            json!([group, "Uncertain", "", null, ""]),
            json!([hook(ROOM, "uncertain", "Uncertain", None)]),
        );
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
        assert!(ready(&owner).await["capabilities"]["extendedFlags"].as_array().unwrap()
            .contains(&json!("conversationWebhooks")));
        let first = token(ROOM, "first");
        let listing = successful(receive(query(&owner, "list", "getConversationIntegrations", None)).await);
        assert_eq!(listing, json!({
            "apps":[], "canAddApps":false, "canCreateWebhook":true,
            "webhooks":[{"id":first,"name":"Builds","avatarURL":AVATAR,"allowedActions":["editWebhook","deleteWebhook"]}]
        }));
        assert_private_fields_absent(&listing);
        let mut cache = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
        let avatar = serde_json::to_vec(&json!({"type":"remoteImage","url":AVATAR})).unwrap();
        let mut found = 0;
        cache.read(|storage| storage.read_media(MediaProjection::VisibleSources {
            key: &avatar,
            now: now().timestamp() as f64,
        }, |_| {
            found += 1;
            Ok(())
        })).unwrap();
        assert_eq!(found, 1);

        assert_eq!(successful(receive(query(&owner, "url", "getWebhookDeliveryURL", Some(&first))).await), URL);
        assert_failure(receive(query(&owner, "revoked", "getWebhookDeliveryURL", Some(&first))).await, "unsupportedOperation");
        assert_failure(receive(query(&owner, "foreign-listing", "getConversationIntegrations", None)).await, "providerFailure");
        let foreign = token("foreign", "first");
        assert_failure(receive(query(&owner, "foreign-link", "getWebhookDeliveryURL", Some(&foreign))).await, "notAuthorized");
        assert_failure(receive(edit(&owner, "foreign", json!({"type":"deleteWebhook","webhookID":foreign}))).await, "notAuthorized");

        let create = json!({"type":"createWebhook","name":"Deploys","avatarURL":AVATAR});
        let result = successful(receive(edit(&owner, "create", create.clone())).await);
        assert_eq!(result["isConfirmed"], true);
        assert_private_fields_absent(&result);
        assert_eq!(successful(receive(edit(&owner, "create", create)).await), result);

        let new = token(ROOM, "new");
        let update = json!({"type":"editWebhook","webhookID":new,"name":"Releases","avatarURL":""});
        let result = successful(receive(edit(&owner, "edit", update.clone())).await);
        assert_private_fields_absent(&result);
        assert_eq!(successful(receive(edit(&owner, "edit", update)).await), result);
        let delete = json!({"type":"deleteWebhook","webhookID":new});
        let result = successful(receive(edit(&owner, "delete", delete.clone())).await);
        assert_eq!(result["isConfirmed"], true);
        assert_eq!(successful(receive(edit(&owner, "delete", delete)).await), result);

        let uncertain = json!({"type":"createWebhook","name":"Uncertain","avatarURL":""});
        assert_failure(receive(edit(&owner, "uncertain", uncertain.clone())).await, "operationUnknown");
        assert_failure(receive(edit(&owner, "uncertain", uncertain)).await, "operationUnknown");
    }).await.unwrap();

    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn assert_private_fields_absent(value: &Value) {
    let serialized = serde_json::to_string(value).unwrap();
    assert!(!serialized.contains(TOKEN) && !serialized.contains(URL));
}

fn view(listener: &TcpListener, granted: bool) {
    let mut metadata = Vec::new();
    part(&mut metadata, 1, &group(ROOM));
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
        &details_request(ROOM),
        &response,
    );

    let owner = address("self", ROOM, 0);
    let mut request = Vec::new();
    part(&mut request, 1, &owner);
    part(&mut request, 100, HEADER);
    let mut grants = Vec::new();
    part(&mut grants, 1, &owner);
    let mut explicit = Vec::new();
    for grant in [30, 35] {
        number(&mut grants, 2, u64::from(grant));
        number(&mut explicit, grant, u64::from(granted));
    }
    part(&mut grants, 3, &explicit);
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
    part(&mut response, 2, &row("self", ROOM, 0, 2, 3));
    respond(listener, "get_membership", AUTH, &request, &response);
}

fn web_group(id: &str) -> Value {
    json!([format!("space/{id}"), id, 2])
}

fn hook(group: &str, id: &str, name: &str, avatar: Option<&str>) -> Value {
    let mut fields = vec![
        json!([web_group(group), id]),
        json!(TOKEN),
        json!(URL),
        Value::Null,
        Value::Null,
        json!(name),
    ];
    if let Some(avatar) = avatar {
        fields.extend([Value::Null, Value::Null, Value::Null, json!(avatar)]);
    }
    Value::Array(fields)
}

fn token(group: &str, id: &str) -> String {
    let mut address = Vec::new();
    part(&mut address, 1, format!("space/{group}").as_bytes());
    part(&mut address, 2, group.as_bytes());
    number(&mut address, 3, 2);
    let mut reference = Vec::new();
    part(&mut reference, 1, &address);
    part(&mut reference, 2, id.as_bytes());
    STANDARD.encode(reference)
}

fn rpc(listener: &TcpListener, name: &str, input: Value, output: Value) {
    let (mut socket, _) = batch(listener, "BATCH=initial", name, "/app", input);
    let text = format!(
        ")]}}'\n{}\n",
        json!([["wrb.fr", name, serde_json::to_string(&output).unwrap()]])
    );
    reply(socket.get_mut(), text.as_bytes(), "");
}

fn list(listener: &TcpListener, output: Value) {
    rpc(listener, "yVxlUd", json!([web_group(ROOM)]), output);
}

fn query(owner: &EmbeddedHost, id: &str, operation: &str, token: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        id,
        operation,
        json!({"conversationID":"space/one","webhookID":token}),
        context("session"),
    )
}

fn edit(owner: &EmbeddedHost, id: &str, change: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "mutateConversation",
        json!({
            "conversationID":"space/one","expectedRevision":"82","operationID":id,"mutation":change
        }),
        context("session"),
    )
}
