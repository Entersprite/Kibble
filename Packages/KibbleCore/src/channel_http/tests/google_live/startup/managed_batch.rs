use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_own_status::{boot, bootstrap, collect, date, live},
    *,
};
use crate::{
    channel_http::BatchContext,
    service_wire::host::runtime::{EmbeddedHost, PendingRequest},
    storage::ProjectionQuery,
};

const CUTOFF: i64 = 1_790_000_000_123_456;
const PATH: &str = "/_/DynamiteWebUi/data/batchexecute";

#[tokio::test]
async fn dm_history_clear_uses_bound_batch_scope_and_projects_only_a_confirmed_cutoff() {
    let directory = Directory::new();
    seed(&directory);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (opened, ready) = oneshot::channel();
    let (started, held) = oneshot::channel();
    let (release, continue_reply) = mpsc::channel();
    let server = thread::spawn(move || {
        let dm = direct();
        let room = world_item("one", 30, false);
        let mut poll = boot(&listener, true, &[dm.clone(), room.clone()]);
        opened.send(()).unwrap();

        refresh(&listener, &room);
        refresh(&listener, &dm);
        let (mut wrong, base) = clear_history(&listener, "BATCH=initial");
        assert!((101_000..=109_999).contains(&base));
        reply(
            wrong.get_mut(),
            b")]}'\n29\n[[\"wrb.fr\",\"unrelated\",\"[]\"]]\n",
            "Set-Cookie: BATCH=rotated; Path=/_/\r\n",
        );

        refresh(&listener, &dm);
        let (mut confirmed, next) = clear_history(&listener, "BATCH=rotated");
        assert_eq!(next, base + 100_000);
        started.send(()).unwrap();
        continue_reply.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(confirmed.get_mut(), b")]}'\n21\n[[\"di\",1],[\"af.httprm\",0]]\n44\n[[\"wrb.fr\",\"azPJGe\",\"[\\\"a ] bracket\\\"]\",null,null,null]]\n", "");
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
    time::timeout(Duration::from_secs(13), async {
        ready.await.unwrap();
        loop {
            let bytes = owner.control(|host| host.account_snapshot(
                br#"{"header":{"version":{"major":1,"minor":0},"requestID":"ready"},"operation":"watchAccounts","payload":{}}"#,
                TRUSTED, now(),
            )).unwrap().unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            if value["accounts"][0]["isReady"] == true {
                assert_eq!(value["accounts"][0]["capabilities"]["canDeleteConversations"], true);
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        let stream = live(&owner);
        assert_failure(receive(send(&owner, "space", "space/one")).await, "unsupportedOperation");
        assert_failure(receive(send(&owner, "wrong", "dm/pair")).await, "operationUnknown");
        assert_failure(receive(send(&owner, "wrong", "dm/pair")).await, "operationUnknown");
        assert!(has_message(&directory, b"at-cutoff"));
        assert!(has_message(&directory, b"after-cutoff"));

        let command = send(&owner, "clear", "dm/pair");
        held.await.unwrap();
        assert!(has_message(&directory, b"at-cutoff"));
        let mut events = Vec::new();
        collect(&stream, &mut events);
        assert!(!events.iter().any(|event| event["type"] == "conversationRemoved"));
        release.send(()).unwrap();
        let receipt = successful(receive(command).await);
        assert_eq!(successful(receive(send(&owner, "clear", "dm/pair")).await), receipt);
        collect(&stream, &mut events);
        let removed: Vec<_> = events.iter().filter(|event| event["type"] == "conversationRemoved").cloned().collect();
        assert_eq!(removed, [json!({"type":"conversationRemoved","conversationID":"dm/pair","historyBefore":date(CUTOFF)})]);
        assert!(!has_message(&directory, b"at-cutoff"));
        assert!(has_message(&directory, b"after-cutoff"));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

pub(super) struct BatchCookies {
    scoped: Cookies,
    rotated: bool,
}

impl CookieStore for BatchCookies {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable> {
        if url.path() != PATH {
            return self.scoped.cookie_header(url);
        }
        self.check_batch_scope(url);
        Ok(Some(
            if self.rotated {
                "BATCH=rotated"
            } else {
                "BATCH=initial"
            }
            .into(),
        ))
    }

    fn absorb(&mut self, url: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        if url.path() != PATH {
            return self.scoped.absorb(url, fields);
        }
        self.check_batch_scope(url);
        assert_eq!(fields.len(), 1);
        assert!(fields[0].is_sensitive());
        assert_eq!(fields[0].to_str().unwrap(), "BATCH=rotated; Path=/_/");
        self.rotated = true;
        Ok(())
    }
}

impl BatchCookies {
    pub(super) fn new(scoped: Cookies) -> Self {
        Self {
            scoped,
            rotated: false,
        }
    }

    fn check_batch_scope(&self, url: &Url) {
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.port(), Some(self.scoped.endpoint.port()));
        assert_eq!(url.query(), None);
    }
}

pub(super) fn batch_context() -> BatchContext {
    serde_json::from_value(json!({
        "token":"fixture+at&key", "sessionID":"session/id", "buildLabel":"build+label", "language":"en"
    })).unwrap()
}

fn clear_history(listener: &TcpListener, cookie: &str) -> (BufReader<TcpStream>, i64) {
    batch(
        listener,
        cookie,
        "azPJGe",
        "/app",
        json!([["dm/pair", "pair", 5], CUTOFF]),
    )
}

pub(super) fn batch(
    listener: &TcpListener,
    cookie: &str,
    rpc: &str,
    source: &str,
    payload: Value,
) -> (BufReader<TcpStream>, i64) {
    let (socket, reqid, actual) = batch_request(listener, cookie, rpc, source);
    assert_eq!(actual, payload);
    (socket, reqid)
}

pub(super) fn batch_request(
    listener: &TcpListener,
    cookie: &str,
    rpc: &str,
    source: &str,
) -> (BufReader<TcpStream>, i64, Value) {
    let (mut socket, request) = accept(listener);
    assert_eq!(request.method, "POST");
    let (path, query) = request.target.split_once('?').unwrap();
    assert_eq!(path, PATH);
    let reqid = parameter(&request.target, "_reqid").parse::<i64>().unwrap();
    assert_eq!(
        query,
        format!(
            "rpcids={rpc}&source-path={}&f.sid=session%2Fid&bl=build%2Blabel&hl=en&soc-app=1&soc-platform=1&soc-device=1&_reqid={reqid}&rt=c",
            source.replace('/', "%2F")
        )
    );
    assert_eq!(request.header("cookie"), cookie);
    assert_eq!(
        request.header("content-type"),
        "application/x-www-form-urlencoded;charset=UTF-8"
    );
    assert_eq!(request.header("x-same-domain"), "1");
    assert_eq!(
        request.header("origin"),
        format!("http://{}", listener.local_addr().unwrap())
    );
    assert_eq!(request.optional_header("x-framework-xsrf-token"), None);
    let mut body = vec![0; request.header("content-length").parse().unwrap()];
    socket.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(body.ends_with("&at=fixture%2Bat%26key&"));
    let body = Url::parse(&format!("http://127.0.0.1/?{body}")).unwrap();
    let value = body
        .query_pairs()
        .find_map(|(name, value)| (name == "f.req").then_some(value))
        .unwrap();
    let envelope: Value = serde_json::from_str(&value).unwrap();
    let payload = envelope[0][0][1].as_str().unwrap();
    assert_eq!(envelope, json!([[[rpc, payload, null, "generic"]]]));
    let inner = serde_json::from_str(payload).unwrap();
    assert_eq!(serde_json::to_string(&inner).unwrap(), payload);
    (socket, reqid, inner)
}

fn refresh(listener: &TcpListener, item: &[u8]) {
    respond(
        listener,
        "paginated_world",
        "AUTH=registered",
        WORLD_REQUEST,
        &directory_page(20, &[item.into()]),
    );
}

pub(super) fn direct() -> Vec<u8> {
    let mut item = super::managed_profiles::direct_item();
    number(&mut item, 3, CUTOFF as u64);
    item
}

fn send(owner: &EmbeddedHost, id: &str, address: &str) -> PendingRequest {
    submit_control(
        owner,
        id,
        "sendCommand",
        json!({"operationID":id,"command":{
            "type":"conversationAction","conversationID":address,"action":"delete"
        }}),
        context("session"),
    )
}

fn seed(directory: &Directory) {
    let mut host = directory.host();
    let provider = host.open_provider("cache", now()).unwrap();
    let frames = [
        json!({"type":"conversationsChanged","conversations":[{"id":"dm/pair","kind":"directMessage"}]}),
        json!({"type":"messageReceived","message":{"id":"at-cutoff","conversationID":"dm/pair",
            "threadID":"topic","sender":"peer","createdAt":date(CUTOFF),"text":"old"}}),
        json!({"type":"messageReceived","message":{"id":"after-cutoff","conversationID":"dm/pair",
            "threadID":"topic","sender":"peer","createdAt":date(CUTOFF+1_000_000),"text":"new"}}),
    ].map(|event| serde_json::to_vec(&event).unwrap());
    host.commit_provider(
        &provider,
        &ProviderDelivery {
            id: "batch-seed",
            events: &frames.each_ref().map(Vec::as_slice),
            previous_checkpoint: None,
            checkpoint: None,
            is_live: false,
        },
        now(),
    )
    .unwrap();
}

fn has_message(directory: &Directory, id: &[u8]) -> bool {
    let mut database = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
    database
        .read(|storage| {
            let mut found = false;
            storage.read_projection(ProjectionQuery::RawMessage(id), |_| {
                found = true;
                Ok(())
            })?;
            Ok(found)
        })
        .unwrap()
}
