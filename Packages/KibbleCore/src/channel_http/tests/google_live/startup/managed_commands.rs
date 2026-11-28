use super::{super::writes, *};
use crate::service_wire::{
    ReplyResult, Response,
    host::runtime::{EmbeddedHost, GoogleStart, PendingRequest, RequestContext},
};

#[tokio::test]
async fn embedded_commands_share_the_live_session_and_settle_abandoned_receipts() {
    let directory = Directory::new();
    directory.seed_registry();
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let candidates = owner.google_start_targets().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].account, "cache");
    assert_eq!(candidates[0].revision, "initial:cache");
    assert_eq!(candidates[0].self_id, "self");
    assert_eq!(candidates[0].credential_generation, "test");
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (world_pending, wait_world) = oneshot::channel();
    let (send_world, release_world) = mpsc::channel();
    let (poll_pending, wait_poll) = oneshot::channel();
    let (write_pending, wait_write) = oneshot::channel();
    let (return_write, release_write) = mpsc::channel();
    let (second_pending, wait_second) = oneshot::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(&listener, &[]);
        let (mut world, body) = next_rpc_with_body(&listener, "paginated_world", "AUTH=registered");
        assert_eq!(body, WORLD_REQUEST);
        world_pending.send(()).unwrap();
        release_world.recv_timeout(Duration::from_secs(5)).unwrap();
        let directory = directory_page(20, &[world_item("one", 30, false)]);
        reply(world.get_mut(), STANDARD.encode(directory).as_bytes(), "");
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        poll_pending.send(()).unwrap();
        let mut first = post(&listener, "AUTH=registered", "3");
        write_pending.send(()).unwrap();
        let echo = frame(&json!([[
            2,
            live_message("one", "echo", 31, "Live while posting")
        ]]));
        reply(
            poll.get_mut(),
            &echo,
            "Set-Cookie: AUTH=poll-rotated; Path=/u/2/\r\n",
        );
        let (mut next_poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        assert_eq!(request.header("cookie"), "AUTH=poll-rotated");
        release_write.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(first.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
        let mut second = post(&listener, "AUTH=poll-rotated", "4");
        second_pending.send(()).unwrap();
        assert_eq!(second.read(&mut [0]).unwrap(), 0);
        assert_eq!(next_poll.read(&mut [0]).unwrap(), 0);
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
    time::timeout(Duration::from_secs(5), wait_world)
        .await
        .unwrap()
        .unwrap();
    assert_failure(receive(send(&owner, "too-early")).await, "overloaded");
    assert_failure(
        receive(operation(&owner, "too-early")).await,
        "operationUnknown",
    );
    send_world.send(()).unwrap();
    time::timeout(Duration::from_secs(5), wait_poll)
        .await
        .unwrap()
        .unwrap();
    let stream = owner
        .control(|host| host.open_live_events(EVENTS, TRUSTED, now()))
        .unwrap()
        .unwrap();
    let prior = super::managed_directory::ready(&owner).await;
    assert!(owner.google_start_targets().unwrap().is_empty());

    let mut first = send(&owner, "first");
    time::timeout(Duration::from_secs(5), wait_write)
        .await
        .unwrap()
        .unwrap();
    assert!(first.try_next().unwrap().is_none());
    let in_progress = successful(receive(operation(&owner, "first")).await);
    assert_eq!(in_progress["state"], "dispatching");
    let mut live = Vec::new();
    time::timeout(Duration::from_secs(5), async {
        while live.is_empty() {
            read_messages(&stream, &mut live);
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(live, [("echo".into(), true)]);
    drop(first);
    return_write.send(()).unwrap();
    let settled = time::timeout(Duration::from_secs(5), async {
        loop {
            let receipt = successful(receive(operation(&owner, "first")).await);
            if receipt["state"] == "succeeded" {
                return receipt;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(successful(receive(send(&owner, "first")).await), settled);

    let second = send(&owner, "second");
    time::timeout(Duration::from_secs(5), wait_second)
        .await
        .unwrap()
        .unwrap();
    let mut other = context("other");
    other.principal = "foreign".into();
    assert_failure(
        receive(submit_control(
            &owner,
            "denied-disable",
            "setAccountEnabled",
            json!({"enabled":false}),
            other,
        ))
        .await,
        "notAuthorized",
    );
    let disabled = successful(receive(enable(&owner, false)).await);
    assert_eq!(disabled["isEnabled"], false);
    assert_eq!(disabled["isReady"], false);
    assert!(disabled.get("runtimeID").is_none());
    assert!(owner.google_start_targets().unwrap().is_empty());
    assert!(matches!(stream.try_next(), LiveEventPoll::Closed));
    assert_failure(receive(second).await, "operationUnknown");
    let unknown = successful(receive(operation(&owner, "second")).await);
    assert_eq!(unknown["state"], "unknown");
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    drop(owner);
    let reopened = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    assert!(reopened.google_start_targets().unwrap().is_empty());
    let path = directory.0.join("service/Y2FjaGU=/service.sqlite");
    assert!(path.is_file());
    reopened
        .control(move |host| {
            host.bind_account("cache", &CString::new(path.to_str().unwrap()).unwrap())
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        successful(receive(operation(&reopened, "first")).await),
        settled
    );
    assert_eq!(
        successful(receive(operation(&reopened, "second")).await),
        unknown
    );
    let enabled = successful(receive(enable(&reopened, true)).await);
    assert_eq!(enabled["isEnabled"], true);
    assert_eq!(enabled["revision"], prior["revision"]);
    assert_eq!(reopened.google_start_targets().unwrap().len(), 1);
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (started, starting) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut identity = next_rpc(&listener, "get_self_user_status", "AUTH=original");
        started.send(()).unwrap();
        assert_eq!(identity.read(&mut [0]).unwrap(), 0);
    });
    reopened
        .start_loopback(super::managed_own_status::bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(5), starting)
        .await
        .unwrap()
        .unwrap();
    let bytes = reopened.control(|host| host.account_snapshot(
        br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#, TRUSTED, now(),
    )).unwrap().unwrap();
    let account = &serde_json::from_slice::<Value>(&bytes).unwrap()["accounts"][0];
    assert_ne!(account["runtimeID"], prior["runtimeID"]);
    assert_eq!(account["connection"]["type"], "connecting");
    assert!(reopened.google_start_targets().unwrap().is_empty());
    reopened.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn enable(owner: &EmbeddedHost, enabled: bool) -> PendingRequest {
    submit_control(
        owner,
        "enabled",
        "setAccountEnabled",
        json!({"enabled":enabled}),
        context("session"),
    )
}

fn post(listener: &TcpListener, auth: &str, counter: &str) -> BufReader<TcpStream> {
    let (mut socket, request) = accept(listener);
    assert_eq!(
        request.target.split_once('?').unwrap().0,
        "/u/2/api/create_topic"
    );
    assert_eq!(parameter(&request.target, "c"), counter);
    assert_eq!(
        request.header("cookie"),
        format!("COMPASS=old; {auth}; COMPASS=new")
    );
    assert_eq!(request.header("x-framework-xsrf-token"), "test");
    let mut bytes = vec![0; request.header("content-length").parse().unwrap()];
    socket.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, writes::hex(writes::CREATE_TOPIC));
    socket
}

fn request(owner: &EmbeddedHost, bytes: Vec<u8>) -> PendingRequest {
    owner.request(bytes, context("session")).unwrap()
}

pub(super) fn context(session: &str) -> RequestContext {
    RequestContext {
        principal: "owner".into(),
        device: "device".into(),
        session: session.into(),
        grants: vec!["cache".into()],
        all_accounts: false,
        can_link: false,
    }
}

fn send(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    request(
        owner,
        writes::frame_request(id, Some(writes::simple_send())),
    )
}

fn operation(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    request(owner, writes::frame_request(id, None))
}

pub(super) async fn receive(mut pending: PendingRequest) -> ReplyResult {
    let frame = time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(frame) = pending.try_next().unwrap() {
                return frame.unwrap();
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    Response::decode(&frame).unwrap().result
}

pub(super) fn successful(result: ReplyResult) -> Value {
    match result {
        ReplyResult::Success(value) => value,
        other => panic!("expected a receipt, got {other:?}"),
    }
}

pub(super) fn assert_failure(result: ReplyResult, expected: &str) {
    assert!(matches!(result, ReplyResult::Failure { code, .. } if code == expected));
}
