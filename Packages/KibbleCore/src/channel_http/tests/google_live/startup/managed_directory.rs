use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEAD: i64 = 1_790_000_000_123_456;
const WATCH: &[u8] = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#;

#[tokio::test]
async fn directory_refresh_joins_waiters_and_merges_without_advancing_provider_revisions() {
    let directory = Directory::new();
    seed_hidden(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (fetch_started, held) = oneshot::channel();
    let (resume, release) = mpsc::channel();
    let (last_started, last_held) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(
            &listener,
            true,
            &[
                world_item("one", 30, false),
                world_item("explicitly-hidden", 30, false),
                world_item("omitted", 30, false),
            ],
        );
        let mut refresh = next_directory(&listener);
        let arrival = frame(&json!([[
            2,
            live_message("one", "thread", 31, "A new root")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", arrival.len()).unwrap();
        poll.get_mut().write_all(&arrival).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        fetch_started.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            refresh.get_mut(),
            &directory_page(
                88,
                &[
                    world_item("one", 80, false),
                    world_item("explicitly-hidden", 80, true),
                    world_item("new", 80, false),
                    world_item("retired", 80, false),
                    Vec::new(),
                ],
            ),
            "",
        );

        let mut recovery = next_directory(&listener);
        reply(
            recovery.get_mut(),
            &directory_page(90, &[world_item("new", 81, false)]),
            "",
        );

        let mut last = next_directory(&listener);
        last_started.send(()).unwrap();
        assert_eq!(
            last.read(&mut [0]).unwrap(),
            0,
            "generation stop cancels a held directory query"
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        let summary = ready(&owner).await;
        let read_caps = successful(
            receive(submit_control(
                &owner,
                "capabilities",
                "getCapabilities",
                json!({}),
                context("session"),
            ))
            .await,
        );
        assert_eq!(read_caps, summary["capabilities"]);
        assert_eq!(read_caps["canSendMessages"], true);
        assert_eq!(read_caps["canSendAttachments"], true);
        assert_eq!(read_caps["canDeleteConversations"], false);
        assert_eq!(read_caps["canSearchMessages"], false);
        assert_eq!(read_caps["supportsThreads"], true);
        let cached = successful(receive(load(&owner, "startup-cache", json!(300))).await);
        assert_eq!(
            ids(&cached),
            ["space/explicitly-hidden", "space/omitted", "space/one"]
        );
        for age in [json!(-1), json!(301), json!("30")] {
            assert_failure(
                receive(load(&owner, "invalid", age)).await,
                "invalidRequest",
            );
        }
        let mut untrusted = context("other");
        untrusted.grants.clear();
        assert_failure(
            receive(submit_control(
                &owner,
                "no-grant",
                "loadConversations",
                json!({"maximumAge":0}),
                untrusted,
            ))
            .await,
            "notAuthorized",
        );

        let stream = live(&owner);
        let original = load(&owner, "refresh", json!(0));
        held.await.unwrap();
        let second = load(&owner, "same-refresh", json!(30));
        owner.control(|_| ()).unwrap();
        drop(original);
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .any(|event| event["message"]["id"] == "thread")
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let checkpoint = provider_cursor(&directory);
        resume.send(()).unwrap();
        let merged = successful(receive(second).await);
        assert_eq!(ids(&merged), ["space/new", "space/omitted", "space/one"]);
        let one = merged
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "space/one")
            .unwrap();
        assert_eq!(one["latestMainMessageAt"], date(HEAD));
        assert_eq!(provider_cursor(&directory), checkpoint);
        assert_eq!(
            successful(receive(load(&owner, "warm", json!(30))).await),
            merged
        );

        let recovered = successful(receive(load(&owner, "recovered", Value::Null)).await);
        assert_eq!(recovered, merged);
        collect(&stream, &mut events);
        let worlds: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "conversationsChanged")
            .collect();
        assert_eq!(worlds.len(), 1);
        assert_eq!(ids(&worlds[0]["conversations"]), ids(&merged));
        let phases: Vec<_> = events
            .iter()
            .filter(|event| event["syncStatus"]["resource"] == "directoryDetails")
            .map(|event| event["syncStatus"]["phase"].as_str().unwrap())
            .collect();
        assert_eq!(phases, ["failed", "ready"]);
        assert_eq!(provider_cursor(&directory), checkpoint);

        let last = load(&owner, "shutdown-while-reading", json!(0));
        last_held.await.unwrap();
        owner.stop_google("cache".into()).unwrap();
        assert_failure(receive(last).await, "overloaded");
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn load(owner: &EmbeddedHost, id: &str, age: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "loadConversations",
        json!({"maximumAge":age}),
        context("session"),
    )
}

pub(super) async fn ready(owner: &EmbeddedHost) -> Value {
    loop {
        let summary = owner
            .control(|host| host.account_snapshot(WATCH, TRUSTED, now()))
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_slice(&summary).unwrap();
        if value["accounts"][0]["connection"]["type"] == "connected" {
            return value["accounts"][0].clone();
        }
        time::sleep(Duration::from_millis(5)).await;
    }
}

fn ids(value: &Value) -> Vec<&str> {
    let mut ids: Vec<_> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

fn next_directory(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "paginated_world", AUTH);
    assert_eq!(body, WORLD_REQUEST);
    socket
}

fn seed_hidden(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    host.commit_provider(&provider, &ProviderDelivery {
        id: "prior-hide",
        events: &[br#"{"type":"conversationRemoved","conversationID":"space/retired","historyBefore":"2026-09-21T14:13:20.123456Z"}"#],
        previous_checkpoint: None, checkpoint: None, is_live: false,
    }, now()).unwrap();
}

fn provider_cursor(directory: &Directory) -> Value {
    database(&directory.0.join("service/Y2FjaGU=/service.sqlite"))
        .read(|storage| {
            let mut value = Value::Null;
            storage.provider_checkpoint(|bytes| {
                value = serde_json::from_slice(bytes).unwrap();
                Ok(())
            })?;
            Ok(value)
        })
        .unwrap()
}
