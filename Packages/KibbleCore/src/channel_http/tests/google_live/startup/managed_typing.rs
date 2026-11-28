use super::{
    managed_activity::{ACTIVE, attach, forward},
    managed_commands::{assert_failure, context, receive, successful},
    *,
};
use crate::service_wire::host::runtime::{
    EmbeddedHost, GoogleStart, PendingRequest, RequestContext,
};

const AUTH: &str = "AUTH=registered";
const TYPING_REPLY: &[u8] = &[8, 1];

#[tokio::test]
async fn typing_policy_waits_for_provider_withdrawal_and_detach_keeps_other_claims() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let (first_started, first_held) = oneshot::channel();
    let (first_stopped, stop_held) = oneshot::channel();
    let (respond_to_start, finish_start) = mpsc::channel();
    let (respond_to_stop, finish_stop) = mpsc::channel();
    let (first_claim, first_unthreaded) = oneshot::channel();
    let (shared, both_claims) = oneshot::channel();
    let (inspect, inspect_remaining) = mpsc::channel();
    let (remaining, only_peer) = oneshot::channel();
    let (removed, last_gone) = oneshot::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        register(&listener);
        let (mut poll, _) = handshake(&listener);
        poll.get_mut().write_all(b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        let mut ping = forward(&listener, "synthetic", AUTH, "0", "1", ACTIVE);
        reply(ping.get_mut(), &[], "");
        respond(
            &listener,
            "paginated_world",
            AUTH,
            WORLD_REQUEST,
            &directory_page(
                20,
                &[world_item("one", 30, false), world_item("two", 30, false)],
            ),
        );
        opened.send(()).unwrap();

        let mut start = typing_rpc(&listener, Some("topic"), true);
        first_started.send(()).unwrap();
        let echo = frame(&json!([[
            2,
            live_message("one", "typing-echo", 31, "Live while typing")
        ]]));
        write!(poll.get_mut(), "{:x}\r\n", echo.len()).unwrap();
        poll.get_mut().write_all(&echo).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        finish_start.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(start.get_mut(), TYPING_REPLY, "");

        let mut refused = typing_rpc(&listener, Some("topic"), false);
        reply(refused.get_mut(), &[0], "");
        let mut stop = typing_rpc(&listener, Some("topic"), false);
        first_stopped.send(()).unwrap();
        finish_stop.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(stop.get_mut(), TYPING_REPLY, "");
        let mut renewed = typing_rpc(&listener, Some("topic"), true);
        reply(renewed.get_mut(), TYPING_REPLY, "");
        let mut clear = typing_rpc(&listener, Some("topic"), false);
        reply(clear.get_mut(), TYPING_REPLY, "");

        let mut first = typing_rpc(&listener, None, true);
        reply(first.get_mut(), TYPING_REPLY, "");
        first_claim.send(()).unwrap();
        let mut second = typing_rpc(&listener, None, true);
        reply(second.get_mut(), TYPING_REPLY, "");
        shared.send(()).unwrap();
        inspect_remaining
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        thread::sleep(Duration::from_millis(75));
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "detaching one client must leave the peer's typing claim in place"
        );
        listener.set_nonblocking(false).unwrap();
        remaining.send(()).unwrap();

        let mut last = typing_rpc(&listener, None, false);
        reply(last.get_mut(), TYPING_REPLY, "");
        removed.send(()).unwrap();
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(
            GoogleStart {
                account: "cache".into(),
                revision: "initial:cache".into(),
                account_index: Some(2),
                user_agent: "fixture".into(),
                api_key: "fixture".into(),
                xsrf_token: Some("test".into()),
                punctual_key: None,
                batch: None,
            },
            transport,
            cookies,
        )
        .unwrap();

    time::timeout(Duration::from_secs(14), async {
        ready.await.unwrap();
        loop {
            let accounts = owner.control(|host| host.account_snapshot(
                br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#,
                TRUSTED, now(),
            )).unwrap().unwrap();
            let value: Value = serde_json::from_slice(&accounts).unwrap();
            if value["accounts"][0]["connection"]["type"] == "connected" {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let stream = owner.control(|host| host.open_live_events(EVENTS, TRUSTED, now())).unwrap().unwrap();
        let lease = attach(&owner, "session", "1").await;
        let peer = attach(&owner, "peer", "1").await;
        let set = |name: &str, sequence: &str, conversation: &str, thread: Option<&str>, active| {
            hint(&owner, name, &lease, context("session"), sequence, (conversation, thread), active)
        };
        assert_failure(receive(set("default-denied", "1", "space/one", None, true)).await, "privacyDenied");
        let allow_default = json!({"header":{"version":{"major":1,"minor":0},"requestID":"allow-default"},
            "operation":"setDefaultPolicy","payload":{"expectedRevision":"0","rule":{"sharesTyping":true}}});
        successful(receive(owner.request(serde_json::to_vec(&allow_default).unwrap(), RequestContext {
            all_accounts: true, ..context("session")
        }).unwrap()).await);
        assert_failure(receive(set("unknown", "1", "space/unknown", None, true)).await, "privacyDenied");
        assert_eq!(successful(receive(policy(&owner, "set-override", "0:1", true)).await)["revision"], "1:1");
        assert_failure(receive(set("section-denied", "1", "space/two", None, true)).await, "privacyDenied");
        successful(receive(set("start", "2", "space/one", Some("topic"), true)).await);
        first_held.await.unwrap();
        successful(receive(set("old-stop", "1", "space/one", Some("topic"), false)).await);
        assert_failure(receive(set("conflict", "2", "space/one", Some("topic"), false)).await, "operationConflict");
        let mut revoke = policy(&owner, "revoke", "1:1", false);
        let effective = successful(receive(submit_control(&owner, "read-saved", "getAccountPolicy", json!({}), context("session"))).await);
        assert_eq!(effective["revision"], "2:1");
        assert!(revoke.try_next().unwrap().is_none());
        let mut live = Vec::new();
        while live.is_empty() {
            read_messages(&stream, &mut live);
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(live, [("typing-echo".into(), true)]);
        assert_failure(receive(set("rejected-after-revoke", "3", "space/one", Some("topic"), true)).await, "privacyDenied");
        successful(receive(set("stop-allowed", "4", "space/one", Some("topic"), false)).await);
        let mut restore = policy(&owner, "restore", "2:1", true);
        let effective = successful(receive(submit_control(&owner, "read-restored", "getAccountPolicy", json!({}), context("peer"))).await);
        assert_eq!(effective["revision"], "3:1");
        successful(receive(set("fresh-claim", "5", "space/one", Some("topic"), true)).await);
        respond_to_start.send(()).unwrap();
        stop_held.await.unwrap();
        assert!(revoke.try_next().unwrap().is_none());
        assert!(restore.try_next().unwrap().is_none());
        respond_to_stop.send(()).unwrap();
        assert_eq!(successful(receive(revoke).await)["revision"], "2:1");
        assert_eq!(successful(receive(restore).await)["revision"], "3:1");
        successful(receive(set("clear-topic", "6", "space/one", Some("topic"), false)).await);

        successful(receive(set("first-claim", "1", "space/one", None, true)).await);
        first_unthreaded.await.unwrap();
        // A caller with a different session cannot reuse the first attachment.
        assert_failure(receive(hint(&owner, "forge", &lease, context("peer"), "1", ("space/one", None), true)).await,
            "clientAttachmentExpired");
        successful(receive(hint(&owner, "peer-claim", &peer, context("peer"), "1", ("space/one", None), true)).await);
        both_claims.await.unwrap();
        successful(receive(submit_control(&owner, "detach-first", "detachAccountClient", json!({"attachmentID":lease}), context("session"))).await);
        inspect.send(()).unwrap();
        only_peer.await.unwrap();
        successful(receive(submit_control(&owner, "detach-peer", "detachAccountClient", json!({"attachmentID":peer}), context("peer"))).await);
        last_gone.await.unwrap();
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn hint(
    owner: &EmbeddedHost,
    name: &str,
    lease: &str,
    context: RequestContext,
    sequence: &str,
    target: (&str, Option<&str>),
    active: bool,
) -> PendingRequest {
    submit_control(
        owner,
        name,
        "sendHint",
        json!({"attachmentID":lease,"sequence":sequence,
        "command":{"type":"setTyping","conversationID":target.0,"threadID":target.1,"isTyping":active}}),
        context,
    )
}

fn policy(owner: &EmbeddedHost, name: &str, expected: &str, allowed: bool) -> PendingRequest {
    let rule = |scope, shares_typing| {
        json!({"scope":scope,"value":{"type":"rule","rule":{"sharesTyping":shares_typing}},
        "modifiedAt":"2026-01-01T00:00:00.000Z","modifiedBy":"device"})
    };
    submit_control(
        owner,
        name,
        "setAccountPolicy",
        json!({"expectedRevision":expected,"settings":{"schemaVersion":1,"records":[
            rule(json!({"type":"section","section":"spaces"}), false),
            rule(json!({"type":"conversation","conversationID":"space/one"}), allowed)
        ]}}),
        context("session"),
    )
}

fn typing_rpc(listener: &TcpListener, thread: Option<&str>, active: bool) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, "set_typing_state", AUTH);
    let group = [10, 5, 10, 3, b'o', b'n', b'e'];
    let mut context = Vec::new();
    if let Some(thread) = thread {
        let mut topic = Vec::new();
        part(&mut topic, 2, thread.as_bytes());
        part(&mut topic, 3, &group);
        part(&mut context, 2, &topic);
    } else {
        part(&mut context, 1, &group);
    }
    let mut expected = Vec::new();
    number(&mut expected, 1, if active { 1 } else { 2 });
    part(&mut expected, 2, &context);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    socket
}
