use super::*;
use crate::service_wire::{
    ReplyResult, Response,
    host::{DownloadDispatch, EndpointError, HostOpenError, RequestStart},
};

const FOREIGN: Session<'_> = Session {
    session: "second-session",
    ..TRUSTED
};

#[tokio::test]
async fn control_and_binary_routes_deliver_an_exact_owned_spool() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (id, job) = start(&host, "first", 80);
    let token = json!({"transferID":id});
    let status = control(&host, "getDownloadTransfer", token.clone(), TRUSTED);
    assert_eq!(status["phase"], "fetching");
    assert!(status.get("byteSize").is_none());
    let retry = begin_result(&host, "first", 80);
    assert_eq!(retry, ReplyResult::Success(status));
    assert_failure(begin_result(&host, "first", 79), "operationConflict");
    assert_failure(
        control_result(&host, "getDownloadTransfer", token.clone(), FOREIGN),
        "notAuthorized",
    );
    assert_failure(
        control_result(&host, "cancelTransfer", token.clone(), FOREIGN),
        "notAuthorized",
    );
    assert_failure(chunk(&host, &id, "0", 1, TRUSTED).0, "operationConflict");

    let server = thread::spawn(move || {
        let mut file = expect(&listener, "DOWNLOAD_URL", "", "original");
        reply(file.get_mut(), b"example", "Content-Type: image/png\r\n");
    });
    time::timeout(
        Duration::from_secs(4),
        session(&host, &provider).run_download(&api, &mut cookies, signals.shutdown, job, now),
    )
    .await
    .unwrap()
    .unwrap();
    server.join().unwrap();
    let ready = control(&host, "getDownloadTransfer", token.clone(), TRUSTED);
    assert_eq!(ready["phase"], "ready");
    assert_eq!(ready["byteSize"], 7);
    let (first, bytes) = chunk(&host, &id, "0", 4, TRUSTED);
    assert_eq!(
        first,
        ReplyResult::Success(json!({"transferID":id,"nextOffset":"4","isComplete":false}))
    );
    assert_eq!(bytes, b"exam");
    let (tail, bytes) = chunk(&host, &id, "4", 10, TRUSTED);
    assert_eq!(
        tail,
        ReplyResult::Success(json!({"transferID":id,"nextOffset":"7","isComplete":true}))
    );
    assert_eq!(bytes, b"ple");
    let (eof, bytes) = chunk(&host, &id, "7", 10, TRUSTED);
    assert_eq!(eof, tail);
    assert!(bytes.is_empty());
    assert_failure(chunk(&host, &id, "8", 1, TRUSTED).0, "invalidRequest");
    let (denied, bytes) = chunk(&host, &id, "0", 5, FOREIGN);
    assert_failure(denied, "notAuthorized");
    assert!(bytes.is_empty());
    ingest(&host, &provider, "delete", &[DELETION]);
    assert_failure(chunk(&host, &id, "0", 5, TRUSTED).0, "notAuthorized");
    assert_eq!(
        control(&host, "cancelTransfer", token.clone(), TRUSTED),
        json!({})
    );
    assert_eq!(control(&host, "cancelTransfer", token, TRUSTED), json!({}));
    assert!(!spool(&directory, &id).exists());
    assert_failure(chunk(&host, &id, "0", 5, TRUSTED).0, "transferExpired");
}

#[tokio::test]
async fn aborting_a_held_download_keeps_the_slot_until_the_writer_drains() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (id, job) = start(&host, "abort", 80);
    let in_flight = spool(&directory, &id);
    let (release, wait) = mpsc::channel();
    let (sent, remote_sent) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut file = expect(&listener, "DOWNLOAD_URL", "", "original");
        file.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhalf")
            .unwrap();
        sent.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let live = session(&host, &provider);
    let (result, ()) = time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            live.run_download(&api, &mut cookies, signals.shutdown, job, now),
            async {
                remote_sent.await.unwrap();
                while !in_flight.join("body").exists() {
                    time::sleep(Duration::from_millis(1)).await;
                }
                let request = frame("cancelTransfer", json!({"transferID":id}));
                let RequestStart::CancelTransfer(cancellation) = host
                    .borrow_mut()
                    .start_request(&request, TRUSTED, now())
                    .unwrap()
                else {
                    panic!("the cancellation replied before the writer drained");
                };
                assert!(in_flight.exists());
                assert_failure(chunk(&host, &id, "0", 1, TRUSTED).0, "transferExpired");
                let reply = Response::decode(&cancellation.finish(&host).await.unwrap()).unwrap();
                assert_eq!(reply.header.request_id, "cancelTransfer");
                assert_eq!(reply.result, ReplyResult::Success(json!({})));
                assert!(!in_flight.exists());
            }
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(!in_flight.exists());
    release.send(()).unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn source_revoked_before_dispatch_stops_the_request_and_shutdown_preserves_the_lease() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (id, job) = start(&host, "revoked", 80);
    let (reserved, late_job) = start(&host, "lease", 80);
    ingest(&host, &provider, "delete", &[DELETION]);
    session(&host, &provider)
        .run_download(&api, &mut cookies, signals.shutdown, job, now)
        .await
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_failure(
        control_result(
            &host,
            "getDownloadTransfer",
            json!({"transferID":id}),
            TRUSTED,
        ),
        "notAuthorized",
    );
    host.borrow_mut().shutdown();
    assert!(matches!(
        ControlHost::open_writable(&directory.0, "contender".into()),
        Err(HostOpenError::OwnerBusy)
    ));
    assert!(spool(&directory, &reserved).exists());
    drop(late_job);
    host.borrow_mut().reap_transfers(now()).unwrap();
    assert!(!spool(&directory, &reserved).exists());
    assert!(ControlHost::open_writable(&directory.0, "next".into()).is_ok());
}

#[test]
fn quota_expiry_cleanup_retries_and_stale_managed_spools_are_bounded() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let _provider = seed(&host);
    let orphan = spool(&directory, "3CD933C9-D2D5-4B61-AC82-5E99B8295CF7");
    let unrelated = spool(&directory, "unmanaged");
    for path in [&orphan, &unrelated] {
        fs::create_dir(path).unwrap();
        fs::write(path.join("body"), b"old").unwrap();
    }
    let mut jobs = Vec::new();
    for op in ["a", "b", "c", "d"] {
        jobs.push(start(&host, op, 128 * 1024 * 1024));
    }
    assert!(!orphan.exists());
    assert!(unrelated.join("body").exists());
    assert_failure(begin_result(&host, "over-budget", 1), "overloaded");
    let beyond = now() + chrono::TimeDelta::minutes(15);
    host.borrow_mut().reap_transfers(beyond).unwrap();
    let path = spool(&directory, &jobs[0].0);
    assert!(path.exists());
    fs::write(path.join("busy"), []).unwrap();
    drop(jobs);
    assert_eq!(
        host.borrow_mut().reap_transfers(beyond),
        Err(EndpointError::Storage)
    );
    assert!(path.exists());
    fs::remove_file(path.join("busy")).unwrap();
    host.borrow_mut().reap_transfers(beyond).unwrap();
    assert!(!path.exists());
}

const DELETION: &[u8] = br#"{"type":"messageDeleted","id":"message","conversationID":"space/one"}"#;

fn spool(directory: &Directory, id: &str) -> PathBuf {
    directory.0.join(format!(".kibble-download-{id}"))
}

fn frame(operation: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "header":{"version":{"major":1,"minor":7},"requestID":operation,"accountID":"cache","accountRevision":"initial:cache"},
        "operation":operation,"payload":payload,
    })).unwrap()
}

fn begin(operation_id: &str, maximum: u64) -> Vec<u8> {
    frame(
        "beginDownloadTransfer",
        json!({
            "operationID":operation_id,"selector":{"type":"attachment","id":TOKEN},
            "rendition":"file","maximumBytes":maximum
        }),
    )
}

fn start(
    host: &RefCell<ControlHost>,
    operation_id: &str,
    maximum: u64,
) -> (String, DownloadDispatch) {
    let RequestStart::Download { reply, dispatch } = host
        .borrow_mut()
        .start_request(&begin(operation_id, maximum), TRUSTED, now())
        .unwrap()
    else {
        panic!("expected a native download job");
    };
    let Response { header, result, .. } = Response::decode(&reply).unwrap();
    assert_eq!(header.request_id, "beginDownloadTransfer");
    assert_eq!(header.version.minor, 7);
    assert_eq!(dispatch.account_id(), "cache");
    let descriptor = ok(result);
    (descriptor["id"].as_str().unwrap().into(), dispatch)
}

fn begin_result(host: &RefCell<ControlHost>, operation_id: &str, maximum: u64) -> ReplyResult {
    let RequestStart::Reply(reply) = host
        .borrow_mut()
        .start_request(&begin(operation_id, maximum), TRUSTED, now())
        .unwrap()
    else {
        panic!("unexpected native download job");
    };
    Response::decode(&reply).unwrap().result
}

fn control(
    host: &RefCell<ControlHost>,
    operation: &str,
    payload: Value,
    owner: Session<'_>,
) -> Value {
    ok(control_result(host, operation, payload, owner))
}

fn control_result(
    host: &RefCell<ControlHost>,
    operation: &str,
    payload: Value,
    owner: Session<'_>,
) -> ReplyResult {
    let RequestStart::Reply(response) = host
        .borrow_mut()
        .start_request(&frame(operation, payload), owner, now())
        .unwrap()
    else {
        panic!("unexpected control effect");
    };
    Response::decode(&response).unwrap().result
}

fn chunk(
    host: &RefCell<ControlHost>,
    id: &str,
    offset: &str,
    count: u64,
    owner: Session<'_>,
) -> (ReplyResult, Vec<u8>) {
    let request = frame(
        "readTransferChunk",
        json!({"transferID": id, "offset": offset, "count": count}),
    );
    let response = host
        .borrow_mut()
        .binary(&request, &[], owner, now())
        .unwrap();
    let reply = Response::decode(&response.header).unwrap();
    assert_eq!(reply.header.request_id, "readTransferChunk");
    assert_eq!(reply.header.version.minor, 7);
    (reply.result, response.body)
}

fn assert_failure(result: ReplyResult, expected: &str) {
    assert_eq!(
        result,
        ReplyResult::Failure {
            code: expected.into(),
            details: None
        }
    );
}

fn ok(result: ReplyResult) -> Value {
    let ReplyResult::Success(value) = result else {
        panic!("wanted success, got {result:?}")
    };
    value
}
