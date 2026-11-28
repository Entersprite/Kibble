use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_history::{message, topic, wait_ready},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const CREATED: u64 = 1_790_000_000_123_456;
const FOLLOWED_REQUEST: &[u8] = &[
    10, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71, 18, 35, 8, 30, 34, 3, 136, 1, 1, 74, 6, 18, 2,
    8, 1, 32, 1, 82, 10, 10, 4, 8, 1, 16, 1, 18, 2, 8, 1, 90, 2, 8, 1, 122, 2, 8, 1, 32, 4, 32, 2,
    32, 5, 32, 6, 32, 7, 32, 3, 40, 1,
];

#[tokio::test]
async fn thread_follow_updates_publish_only_after_confirmation_and_fence_held_listings() {
    let directory = Directory::new();
    seed_hidden(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (change_started, confirmed_pending) = oneshot::channel();
    let (send_confirmation, confirmed_ready) = mpsc::channel();
    let (listing_started, listing_pending) = oneshot::channel();
    let (send_old, old_ready) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut refused = mute_rpc(&listener, false);
        reply(refused.get_mut(), &[16, 1], "");

        let mut follow = mute_rpc(&listener, false);
        change_started.send(()).unwrap();
        confirmed_ready
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        reply(follow.get_mut(), &[8, 1], "");

        let mut held = list_rpc(&listener);
        listing_started.send(()).unwrap();
        let mut unfollow = mute_rpc(&listener, true);
        reply(unfollow.get_mut(), &[8, 1], "");
        old_ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let older = entity(
            "one",
            "thread",
            &[message("one", "thread", "thread", CREATED)],
            None,
        );
        reply(held.get_mut(), &world(&[older]), "");

        let mut retry = list_rpc(&listener);
        // Google can return an empty page containing only an unnamed field.
        reply(retry.get_mut(), &[88, 0], "");

        let mut followed = list_rpc(&listener);
        let visible = entity(
            "one",
            "visible",
            &[
                message("one", "visible", "reply", CREATED + 2),
                message("one", "visible", "visible", CREATED + 1),
            ],
            Some(CREATED),
        );
        let hidden = entity(
            "hidden",
            "secret",
            &[message("hidden", "secret", "secret", CREATED)],
            None,
        );
        reply(followed.get_mut(), &world(&[visible, hidden]), "");

        let mut foreign = list_rpc(&listener);
        let wrong = entity(
            "one",
            "visible",
            &[message("another", "visible", "wrong", CREATED)],
            None,
        );
        reply(foreign.get_mut(), &world(&[wrong]), "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        assert_failure(
            receive(set(&owner, "wrong-ack", "space/one", true)).await,
            "providerFailure",
        );
        assert_failure(
            receive(set(&owner, "wrong-scope", "space/missing", true)).await,
            "invalidRequest",
        );

        let first = set(&owner, "confirm", "space/one", true);
        confirmed_pending.await.unwrap();
        let queued = set(&owner, "abandon-queued", "space/one", false);
        owner.control(|_| ()).unwrap();
        drop(queued);
        drop(first);
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert!(events.iter().all(|event| event["type"] != "threadChanged"));
        send_confirmation.send(()).unwrap();
        loop {
            collect(&stream, &mut events);
            if events
                .iter()
                .any(|event| event["change"]["followed"] == true)
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }

        let pending = list(&owner, "listing");
        listing_pending.await.unwrap();
        assert_eq!(
            successful(receive(set(&owner, "unfollow", "space/one", false)).await),
            json!({})
        );
        send_old.send(()).unwrap();
        assert_eq!(successful(receive(pending).await), json!([]));

        let rows = successful(receive(list(&owner, "visible")).await);
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["id"], "visible");
        assert_eq!(rows[1]["id"], "reply");
        assert_failure(receive(list(&owner, "foreign")).await, "providerFailure");
        collect(&stream, &mut events);
        let changes: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "threadChanged")
            .map(|event| (event["threadID"].as_str().unwrap(), event["change"].clone()))
            .collect();
        assert_eq!(
            changes,
            [
                ("thread", json!({"type":"followed","followed":true})),
                ("thread", json!({"type":"followed","followed":false})),
                ("visible", json!({"type":"followed","followed":true})),
                (
                    "visible",
                    json!({"type":"read","upTo":date(CREATED as i64)})
                ),
            ]
        );
        let pages: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "historyLoaded")
            .collect();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["history"]["messages"], json!([]));
        assert_eq!(pages[1]["history"]["messages"], rows);
        assert!(pages[1]["history"]["conversationID"].is_null());
        assert_eq!(pages[1]["history"]["keepsReactions"], true);
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn set(owner: &EmbeddedHost, request: &str, conversation: &str, followed: bool) -> PendingRequest {
    submit_control(
        owner,
        request,
        "setThreadFollowed",
        json!({"conversationID":conversation,"threadID":"thread","followed":followed}),
        context("session"),
    )
}

fn list(owner: &EmbeddedHost, request: &str) -> PendingRequest {
    submit_control(
        owner,
        request,
        "loadFollowedThreads",
        json!({}),
        context("session"),
    )
}

fn mute_rpc(listener: &TcpListener, muted: bool) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "mark_Topic_mute_state", AUTH);
    let mut expected = Vec::new();
    part(&mut expected, 1, &topic("one", "thread"));
    number(&mut expected, 2, u64::from(muted));
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}

fn list_rpc(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "paginated_world", AUTH);
    assert_eq!(body, FOLLOWED_REQUEST);
    socket
}

fn entity(space: &str, thread: &str, messages: &[Vec<u8>], read: Option<u64>) -> Vec<u8> {
    let mut body = Vec::new();
    part(&mut body, 1, &topic(space, thread));
    for message in messages {
        part(&mut body, 7, message);
    }
    if let Some(read) = read {
        let mut state = Vec::new();
        number(&mut state, 2, read);
        part(&mut body, 11, &state);
    }
    let mut entity = Vec::new();
    part(&mut entity, 1, &body);
    entity
}

fn world(entities: &[Vec<u8>]) -> Vec<u8> {
    let mut response = Vec::new();
    for entity in entities {
        part(&mut response, 7, entity);
    }
    response
}

fn seed_hidden(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    host.commit_provider(
        &provider,
        &ProviderDelivery {
            id: "prior-hidden",
            events: &[br#"{"type":"conversationRemoved","conversationID":"space/hidden"}"#],
            previous_checkpoint: None,
            checkpoint: None,
            is_live: false,
        },
        now(),
    )
    .unwrap();
}
