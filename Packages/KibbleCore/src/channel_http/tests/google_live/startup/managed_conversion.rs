use super::{
    managed_batch::{BatchCookies, batch, batch_context},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_management::{address, details_request, group, row},
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::{
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::ProjectionQuery,
};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const RPC: &str = "JpvLpe";

#[tokio::test]
async fn group_conversion_preserves_identity_and_refuses_stale_or_unconfirmed_results() {
    let directory = Directory::new();
    seed(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (hide, hidden) = oneshot::channel();
    let (release, reply_after_hide) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(
            &listener,
            false,
            &["one", "wrong", "race"].map(|id| {
                let mut row = world_item(id, 30, false);
                number(&mut row, 19, 3);
                row
            }),
        );
        view(&listener, "one", 82, 3, true);
        view(&listener, "wrong", 82, 3, false);
        view(&listener, "one", 82, 3, true);
        view(&listener, "one", 82, 3, true);
        group_read(&listener, "one", "one", 82, 3, false);
        let mut one = convert(&listener, "one");
        reply(one.get_mut(), b")]}'\n[[\"wrb.fr\",\"JpvLpe\",\"[]\"]]", "");
        view(&listener, "one", 83, 4, true);
        view(&listener, "one", 83, 4, true);

        view(&listener, "wrong", 82, 3, true);
        group_read(&listener, "wrong", "wrong", 82, 3, false);
        let mut wrong = convert(&listener, "wrong");
        reply(
            wrong.get_mut(),
            b")]}'\n[[\"wrb.fr\",\"JpvLpe\",\"[]\"]]",
            "",
        );
        group_read(&listener, "wrong", "other", 83, 4, true);

        view(&listener, "race", 82, 3, true);
        group_read(&listener, "race", "race", 82, 3, false);
        let mut race = convert(&listener, "race");
        let action = json!([[[{"6":[21],"8":[[
            {"12":16,"15":[[["race"]],true]}
        ]]}]]]);
        let bytes = frame(&json!([[2, action]]));
        write!(poll.get_mut(), "{:x}\r\n", bytes.len()).unwrap();
        poll.get_mut().write_all(&bytes).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        hide.send(()).unwrap();
        reply_after_hide
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        reply(
            race.get_mut(),
            b")]}'\n[[\"wrb.fr\",\"JpvLpe\",\"[]\"]]",
            "",
        );
        view(&listener, "race", 83, 4, true);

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
        ready(&owner).await;
        let affects = successful(receive(consequences(&owner, "one")).await);
        assert_eq!(affects["requiresHistoryAcknowledgement"], true);
        assert_eq!(
            affects["items"][0],
            json!({
                "topic":{"type":"sameConversation"},"outcome":{"type":"kept"}
            })
        );
        let uncertain = affects["items"].as_array().unwrap();
        assert_eq!(uncertain.len(), 8);
        assert!(
            uncertain[1..]
                .iter()
                .all(|item| item["outcome"]["type"] == "unknown")
        );
        assert_failure(
            receive(consequences(&owner, "wrong")).await,
            "unsupportedOperation",
        );
        assert_failure(
            receive(edit(&owner, "unacknowledged", "one", "82", false)).await,
            "unsupportedOperation",
        );
        assert_failure(
            receive(edit(&owner, "stale", "one", "81", true)).await,
            "providerFailure",
        );
        assert!(has_history(&directory));
        let stream = live(&owner);
        let converted = successful(receive(edit(&owner, "conversion", "one", "82", true)).await);
        assert_eq!(converted["isConfirmed"], true);
        assert_eq!(converted["details"]["conversation"]["id"], "space/one");
        assert_eq!(converted["details"]["conversation"]["kind"], "space");
        assert_eq!(converted["details"]["conversation"]["title"], "Planning");
        assert_eq!(converted["details"]["settings"]["emoji"], "👩‍💻");
        assert_eq!(converted["details"]["revision"], "83");
        assert!(has_history(&directory));
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "conversationUpdated"
                    && event["conversation"] == converted["details"]["conversation"])
        );
        assert_eq!(
            successful(receive(edit(&owner, "conversion", "one", "82", true)).await),
            converted
        );
        assert_failure(
            receive(consequences(&owner, "one")).await,
            "unsupportedOperation",
        );
        assert_failure(
            receive(edit(&owner, "misaddressed", "wrong", "82", true)).await,
            "operationUnknown",
        );
        assert_failure(
            receive(edit(&owner, "misaddressed", "wrong", "82", true)).await,
            "operationUnknown",
        );

        let pending = edit(&owner, "retired", "race", "82", true);
        hidden.await.unwrap();
        while !events.iter().any(|event| {
            event["type"] == "conversationRemoved" && event["conversationID"] == "space/race"
        }) {
            collect(&stream, &mut events);
            time::sleep(Duration::from_millis(5)).await;
        }
        release.send(()).unwrap();
        assert_failure(receive(pending).await, "operationUnknown");
        assert_failure(
            receive(edit(&owner, "retired", "race", "82", true)).await,
            "operationUnknown",
        );
        collect(&stream, &mut events);
        assert!(
            !events
                .iter()
                .any(|event| event["type"] == "conversationUpdated"
                    && event["conversation"]["id"] == "space/race")
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn edit(
    owner: &EmbeddedHost,
    id: &str,
    target: &str,
    revision: &str,
    acknowledged: bool,
) -> PendingRequest {
    submit_control(
        owner,
        id,
        "mutateConversation",
        json!({
            "operationID":id,"conversationID":format!("space/{target}"),"expectedRevision":revision,
            "mutation":{"type":"convertToSpace","name":"Planning","emoji":"👩‍💻","acknowledgingHistoryChange":acknowledged}
        }),
        context("session"),
    )
}

fn consequences(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    submit_control(
        owner,
        "consequences",
        "getConversionConsequences",
        json!({
            "conversationID":format!("space/{id}")
        }),
        context("session"),
    )
}

fn convert(listener: &TcpListener, id: &str) -> BufReader<TcpStream> {
    batch(
        listener,
        "BATCH=initial",
        RPC,
        "/app",
        json!([
            [format!("space/{id}"), id, 2],
            "Planning",
            null,
            null,
            null,
            [["👩‍💻"]],
            [1, 7, 3],
            null,
            null,
            [[6, "SPACE"]]
        ]),
    )
    .0
}

fn view(listener: &TcpListener, id: &str, revision: u64, kind: u64, allowed: bool) {
    group_read(listener, id, id, revision, kind, kind == 4);
    let owner = address("self", id, 0);
    let mut request = Vec::new();
    part(&mut request, 1, &owner);
    part(&mut request, 100, HEADER);
    let mut capability = Vec::new();
    part(&mut capability, 1, &owner);
    number(&mut capability, 2, 55);
    let mut explicit = Vec::new();
    number(&mut explicit, 55, u64::from(allowed));
    part(&mut capability, 3, &explicit);
    let mut response = Vec::new();
    part(&mut response, 1, &capability);
    respond(
        listener,
        "get_group_scoped_capabilities",
        AUTH,
        &request,
        &response,
    );
    if kind == 4 {
        let mut request = Vec::new();
        part(&mut request, 2, &owner);
        part(&mut request, 100, HEADER);
        let mut response = Vec::new();
        part(&mut response, 2, &row("self", id, 0, 2, 3));
        respond(listener, "get_membership", AUTH, &request, &response);
    }
}

fn group_read(
    listener: &TcpListener,
    expected: &str,
    actual: &str,
    revision: u64,
    kind: u64,
    converted: bool,
) {
    let mut metadata = Vec::new();
    part(&mut metadata, 1, &group(actual));
    let title = if converted { "Planning" } else { "Original" };
    part(&mut metadata, 2, title.as_bytes());
    number(&mut metadata, 13, revision);
    number(&mut metadata, 33, kind);
    if converted {
        let mut emoji = Vec::new();
        part(&mut emoji, 1, "👩‍💻".as_bytes());
        let mut avatar = Vec::new();
        part(&mut avatar, 1, &emoji);
        part(&mut metadata, 30, &avatar);
    }
    let mut response = Vec::new();
    part(&mut response, 1, &metadata);
    number(&mut response, 6, 2);
    respond(
        listener,
        "get_group",
        AUTH,
        &details_request(expected),
        &response,
    );
}

fn seed(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    host.commit_provider(&provider, &ProviderDelivery {
        id: "conversion-seed",
        events: &[
            br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"groupDirectMessage"}]}"#,
            br#"{"type":"messageReceived","message":{"id":"already-present","conversationID":"space/one","threadID":"topic","sender":"peer","createdAt":"2026-09-21T14:13:20.123456Z","text":"before"}}"#,
        ],
        previous_checkpoint: None,
        checkpoint: None,
        is_live: false,
    }, now()).unwrap();
}

fn has_history(directory: &Directory) -> bool {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut found = false;
            storage.read_projection(ProjectionQuery::RawMessage(b"already-present"), |_| {
                found = true;
                Ok(())
            })?;
            Ok(found)
        })
        .unwrap()
}
