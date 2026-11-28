use super::*;
use crate::service_wire::host::UploadAdmission;
use std::{boxed::Box, string::ToString};

const OTHER: Session<'_> = Session {
    session: "another-session",
    ..TRUSTED
};

#[tokio::test]
async fn stages_chunks_and_commits_one_reusable_receipt_across_retry_and_reopen() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (sent, received_body) = oneshot::channel();
    let (complete, hold) = mpsc::channel();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            join_space(&listener, &hex(JOINED));
        }
        open_upload(&listener, address, b"abcdef", |file| {
            sent.send(()).unwrap();
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
            reply(file, STANDARD.encode(hex(METADATA)).as_bytes(), "");
        });
        let (mut message, payload) = next_rpc_with_body(&listener, "create_topic", "AUTH=original");
        assert_eq!(payload, hex(SEND_ATTACHMENT));
        reply(message.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
    });
    let live = session(&host, &provider);
    let first = admission(&host, &begin("begin", 6));
    let descriptor = ok(live
        .admit_upload(&api, &mut cookies, signals.shutdown.clone(), first, now)
        .await
        .unwrap());
    let id = descriptor["id"].as_str().unwrap();
    let replayed = admission(&host, &begin("begin", 6));
    assert_eq!(
        ok(live
            .admit_upload(&api, &mut cookies, signals.shutdown.clone(), replayed, now)
            .await
            .unwrap()),
        descriptor
    );
    let receiving = ok(status(&host, id));
    assert_eq!(receiving["phase"], "receiving");
    assert_eq!(receiving["stagedBytes"], 0);
    assert_eq!(receiving["providerBytesSent"], 0);
    let final_payload = json!({"transferID": id, "operationID": "final"});
    assert_failure(
        immediate(call(
            &host,
            "incomplete",
            "finalizeUploadTransfer",
            final_payload.clone(),
            TRUSTED,
        )),
        "invalidRequest",
    );
    assert_failure(chunk(&host, id, 0, b"abc", OTHER), "notAuthorized");
    assert_eq!(
        chunk(&host, id, 0, b"abc", TRUSTED),
        ReplyResult::Success(json!({"transferID":id,"nextOffset":"3","isComplete":false}))
    );
    assert_eq!(
        chunk(&host, id, 0, b"abc", TRUSTED),
        ReplyResult::Success(json!({"transferID":id,"nextOffset":"3","isComplete":false}))
    );
    assert_failure(chunk(&host, id, 1, b"bcd", TRUSTED), "operationConflict");
    assert_failure(chunk(&host, id, 0, b"wrong", TRUSTED), "operationConflict");
    assert_failure(chunk(&host, id, 4, b"e", TRUSTED), "invalidRequest");
    assert_eq!(
        chunk(&host, id, 3, b"def", TRUSTED),
        ReplyResult::Success(json!({"transferID":id,"nextOffset":"6","isComplete":true}))
    );
    assert_failure(
        immediate(call(
            &host,
            "foreign",
            "finalizeUploadTransfer",
            final_payload.clone(),
            OTHER,
        )),
        "notAuthorized",
    );
    let RequestStart::FinalizeUpload(job) = call(
        &host,
        "finish-first",
        "finalizeUploadTransfer",
        final_payload.clone(),
        TRUSTED,
    ) else {
        panic!("no finalization job");
    };
    let (finish, duplicate) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            live.run_upload(&api, &mut cookies, signals.shutdown.clone(), job, now),
            async {
                received_body.await.unwrap();
                let uploading = ok(status(&host, id));
                assert_eq!(uploading["phase"], "uploading");
                assert_eq!(uploading["stagedBytes"], 6);
                assert_eq!(uploading["providerBytesSent"], 6);
                assert_failure(chunk(&host, id, 3, b"def", TRUSTED), "operationConflict");
                let RequestStart::WaitUpload(retry) = call(
                    &host,
                    "finish-retry",
                    "finalizeUploadTransfer",
                    final_payload.clone(),
                    TRUSTED,
                ) else {
                    panic!("matching request did not share the attempt");
                };
                complete.send(()).unwrap();
                retry.finish().await.unwrap()
            }
        )
    })
    .await
    .unwrap();
    let finish = Response::decode(&finish.unwrap()).unwrap();
    let duplicate = Response::decode(&duplicate).unwrap();
    assert_eq!(finish.header.request_id, "finish-first");
    assert_eq!(duplicate.header.request_id, "finish-retry");
    assert_eq!(finish.result, duplicate.result);
    let attachment = value(finish.result);
    assert_eq!(
        attachment,
        json!({"id":"native-upload","name":"provider.dat","contentType":"application/x-test","byteSize":6,"width":320,"height":180})
    );
    assert!(!directory.0.join(format!(".kibble-upload-{id}")).exists());
    drop(host);
    let reopened = RefCell::new(directory.host());
    let provider = reopened.borrow_mut().open_provider("cache", now()).unwrap();
    let live = session(&reopened, &provider);
    assert_eq!(
        immediate(call(
            &reopened,
            "after-reopen",
            "finalizeUploadTransfer",
            final_payload,
            TRUSTED
        )),
        ReplyResult::Success(attachment.clone())
    );
    assert_failure(
        immediate(call(
            &reopened,
            "changed",
            "finalizeUploadTransfer",
            json!({"transferID":"different","operationID":"final"}),
            TRUSTED,
        )),
        "operationConflict",
    );
    let command = frame_request("message", Some(send("space/one", attachment)));
    let sent = time::timeout(
        Duration::from_secs(4),
        live.submit_command(
            &api,
            &mut cookies,
            signals.shutdown,
            dispatch(&reopened, &command),
            now,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ok(sent)["state"], "succeeded");
    server.join().unwrap();
}

#[tokio::test]
async fn cancelling_a_dispatched_upload_drains_the_spool_and_preserves_uncertainty() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (sent, bytes_arrived) = oneshot::channel();
    let (release, hold) = mpsc::channel();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            join_space(&listener, &hex(JOINED));
        }
        open_upload(&listener, address, b"one", |_| {
            sent.send(()).unwrap();
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
        });
    });
    let live = session(&host, &provider);
    let descriptor = ok(live
        .admit_upload(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            admission(&host, &begin("begin", 3)),
            now,
        )
        .await
        .unwrap());
    let id = descriptor["id"].as_str().unwrap();
    value(chunk(&host, id, 0, b"one", TRUSTED));
    let final_payload = json!({"transferID":id,"operationID":"possibly-uploaded"});
    let RequestStart::FinalizeUpload(job) = call(
        &host,
        "finish",
        "finalizeUploadTransfer",
        final_payload.clone(),
        TRUSTED,
    ) else {
        panic!("no finalization job");
    };
    let (result, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(
            live.run_upload(&api, &mut cookies, signals.shutdown, job, now),
            async {
                bytes_arrived.await.unwrap();
                let path = directory.0.join(format!(".kibble-upload-{id}"));
                let RequestStart::CancelTransfer(cancel) = call(
                    &host,
                    "cancel",
                    "cancelTransfer",
                    json!({"transferID":id}),
                    TRUSTED,
                ) else {
                    panic!("cancel replied before drain");
                };
                assert!(path.exists());
                assert_failure(chunk(&host, id, 0, b"one", TRUSTED), "transferExpired");
                assert_eq!(ok(cancel.finish(&host).await.unwrap()), json!({}));
                assert!(!path.exists());
                release.send(()).unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_failure(
        Response::decode(&result.unwrap()).unwrap().result,
        "operationUnknown",
    );
    let receipt = ok(host
        .borrow_mut()
        .handle(&frame_request("possibly-uploaded", None), TRUSTED, now())
        .unwrap());
    assert_eq!(receipt["state"], "unknown");
    assert_failure(
        immediate(call(
            &host,
            "again",
            "finalizeUploadTransfer",
            final_payload,
            TRUSTED,
        )),
        "operationUnknown",
    );
    server.join().unwrap();
}

#[tokio::test]
async fn rejecting_upload_start_records_a_failure_before_any_file_request() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            join_space(&listener, &hex(JOINED));
        }
        let mut begin = start(&listener, "one", 0);
        begin
            .get_mut()
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
    let live = session(&host, &provider);
    let descriptor = ok(live
        .admit_upload(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            admission(&host, &begin("zero", 0)),
            now,
        )
        .await
        .unwrap());
    let id = descriptor["id"].as_str().unwrap();
    let payload = json!({"transferID": id, "operationID": "refused"});
    let RequestStart::FinalizeUpload(job) = call(
        &host,
        "submit",
        "finalizeUploadTransfer",
        payload.clone(),
        TRUSTED,
    ) else {
        panic!("no finalization job");
    };
    let response = time::timeout(
        Duration::from_secs(4),
        live.run_upload(&api, &mut cookies, signals.shutdown, job, now),
    )
    .await
    .unwrap()
    .unwrap();
    let result = Response::decode(&response).unwrap().result;
    assert!(matches!(&result, ReplyResult::Failure { code, .. } if code == "providerFailure"));
    let receipt = ok(host
        .borrow_mut()
        .handle(&frame_request("refused", None), TRUSTED, now())
        .unwrap());
    assert_eq!(receipt["state"], "failed");
    assert_eq!(
        immediate(call(
            &host,
            "retry",
            "finalizeUploadTransfer",
            payload,
            TRUSTED
        )),
        result
    );
    server.join().unwrap();
}

#[tokio::test]
async fn membership_refusal_and_shared_quota_precede_spool_allocation() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let event = json!({"type":"messageReceived","message":{
        "id":"quota-source","conversationID":"space/one","threadID":"thread","sender":"peer",
        "createdAt":"2026-09-20T17:34:44Z","text":"",
        "attachments":[{"id":"quota-attachment","contentType":"image/png","name":"file.png"}]
    }});
    let wire = serde_json::to_vec(&event).unwrap();
    host.borrow_mut()
        .commit_provider(
            &provider,
            &ProviderDelivery {
                id: "quota",
                events: &[&wire],
                previous_checkpoint: None,
                checkpoint: None,
                is_live: false,
            },
            now(),
        )
        .unwrap();
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        join_space(
            &listener,
            &hex("12170a130a080a060a0473656c661a070a050a036f6e651803"),
        );
        for _ in 0..5 {
            join_space(&listener, &hex(JOINED));
        }
    });
    let live = session(&host, &provider);
    let not_member = live
        .admit_upload(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            admission(&host, &begin("denied", 1)),
            now,
        )
        .await
        .unwrap();
    assert_failure(
        Response::decode(&not_member).unwrap().result,
        "notAuthorized",
    );
    let maximum = 128 * 1024 * 1024;
    let RequestStart::Download { reply, dispatch } = call(
        &host,
        "reserve-download",
        "beginDownloadTransfer",
        json!({
            "operationID":"download","selector":{"type":"attachment","id":"quota-attachment"},
            "rendition":"file","maximumBytes":maximum,
        }),
        TRUSTED,
    ) else {
        panic!("unable to reserve download");
    };
    let reserved = ok(reply);
    for id in ["A", "B", "C"] {
        ok(live
            .admit_upload(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                admission(&host, &begin(id, maximum)),
                now,
            )
            .await
            .unwrap());
    }
    let overloaded = live
        .admit_upload(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            admission(&host, &begin("D", 1)),
            now,
        )
        .await
        .unwrap();
    assert_failure(Response::decode(&overloaded).unwrap().result, "overloaded");
    drop(dispatch);
    assert_eq!(
        immediate(call(
            &host,
            "cancel",
            "cancelTransfer",
            json!({"transferID":reserved["id"]}),
            TRUSTED
        )),
        ReplyResult::Success(json!({}))
    );
    ok(live
        .admit_upload(
            &api,
            &mut cookies,
            signals.shutdown,
            admission(&host, &begin("D", 1)),
            now,
        )
        .await
        .unwrap());
    server.join().unwrap();
}

fn open_upload(
    listener: &TcpListener,
    address: SocketAddr,
    bytes: &[u8],
    respond: impl FnOnce(&mut TcpStream),
) {
    let mut begin = start(listener, "one", bytes.len());
    reply(
        begin.get_mut(),
        &[],
        &format!("X-Goog-Upload-URL: http://{address}/u/2/upload/id\r\n"),
    );
    let (mut remote, request) = accept(listener);
    assert_eq!(request.method, "PUT");
    assert_eq!(request.target, "/u/2/upload/id");
    let mut received = vec![0; bytes.len()];
    remote.read_exact(&mut received).unwrap();
    assert_eq!(received, bytes);
    respond(remote.get_mut());
}

fn frame(request_id: &str, operation: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "header":{"version":{"major":1,"minor":7},"requestID":request_id,"accountID":"cache","accountRevision":"initial:cache"},
        "operation":operation,"payload":payload
    })).unwrap()
}

fn begin(id: &str, bytes: u64) -> Vec<u8> {
    frame(
        id,
        "beginUploadTransfer",
        json!({
            "operationID":id,"conversationID":"space/one",
            "metadata":{"byteSize":bytes,"name":"cafe\u{301}\n.dat","contentType":"application/octet-stream"}
        }),
    )
}

fn admission(host: &RefCell<ControlHost>, frame: &[u8]) -> Box<UploadAdmission> {
    let RequestStart::BeginUpload(admission) = host
        .borrow_mut()
        .start_request(frame, TRUSTED, now())
        .unwrap()
    else {
        panic!("no membership admission");
    };
    admission
}

fn call(
    host: &RefCell<ControlHost>,
    id: &str,
    operation: &str,
    payload: Value,
    owner: Session<'_>,
) -> RequestStart {
    host.borrow_mut()
        .start_request(&frame(id, operation, payload), owner, now())
        .unwrap()
}

fn chunk(
    host: &RefCell<ControlHost>,
    id: &str,
    offset: u64,
    bytes: &[u8],
    owner: Session<'_>,
) -> ReplyResult {
    let metadata = frame(
        "write",
        "writeTransferChunk",
        json!({
            "transferID":id,"count":bytes.len(),"offset":offset.to_string()
        }),
    );
    let reply = host
        .borrow_mut()
        .binary(&metadata, bytes, owner, now())
        .unwrap();
    assert!(reply.body.is_empty());
    let response = Response::decode(&reply.header).unwrap();
    assert_eq!(response.header.request_id, "write");
    response.result
}

fn status(host: &RefCell<ControlHost>, id: &str) -> Vec<u8> {
    host.borrow_mut()
        .handle(
            &frame("status", "getUploadTransfer", json!({"transferID":id})),
            TRUSTED,
            now(),
        )
        .unwrap()
}

fn immediate(start: RequestStart) -> ReplyResult {
    let RequestStart::Reply(bytes) = start else {
        panic!("unexpected provider dispatch");
    };
    Response::decode(&bytes).unwrap().result
}

fn ok(bytes: Vec<u8>) -> Value {
    value(Response::decode(&bytes).unwrap().result)
}

fn value(result: ReplyResult) -> Value {
    let ReplyResult::Success(value) = result else {
        panic!("expected success, got {result:?}");
    };
    value
}

fn assert_failure(result: ReplyResult, code: &str) {
    assert_eq!(
        result,
        ReplyResult::Failure {
            code: code.into(),
            details: None
        }
    );
}
