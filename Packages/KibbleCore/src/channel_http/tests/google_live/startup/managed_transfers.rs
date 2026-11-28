use super::{
    super::{attachment, download, writes::hex},
    managed_commands::{assert_failure, context, receive, successful},
    *,
};
use crate::service_wire::{
    ReplyResult, Response,
    host::runtime::{EmbeddedHost, GoogleStart},
};

const FILE: &[u8] = &[0, 255, 13, 42, 0, 10];
const REGISTERED: &str = "AUTH=registered";

#[tokio::test]
async fn embedded_transfers_stage_bytes_share_finalize_and_drain_cancellation() {
    let directory = Directory::new();
    {
        let host = RefCell::new(directory.host());
        let at = std::time::SystemTime::now().into();
        let provider = download::seed_at(&host, at);
        host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
            id: "established-cursor", events: &[], previous_checkpoint: None,
            checkpoint: Some(br#"{"baseline":true,"groups":{"space/one":30},"identity":"self","user":20,"version":1}"#),
            is_live: false,
        }, at).unwrap();
    }
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (poll_open, ready) = oneshot::channel();
    let (uploaded, uploading) = oneshot::channel();
    let (complete, hold_upload) = mpsc::channel();
    let (download_started, downloading) = oneshot::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        open_poll(&listener, &[]);
        respond(
            &listener,
            "paginated_world",
            REGISTERED,
            WORLD_REQUEST,
            &directory_page(20, &[world_item("one", 30, false)]),
        );
        let (mut poll, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "RID"), "rpc");
        poll_open.send(()).unwrap();

        for _ in 0..2 {
            attachment::respond_membership(&listener, &hex(attachment::JOINED), REGISTERED);
        }
        let mut start = attachment::upload_start(&listener, "one", FILE.len(), REGISTERED);
        reply(
            start.get_mut(),
            &[],
            &format!("X-Goog-Upload-URL: http://{address}/u/2/upload/id\r\n"),
        );
        let (mut upload, request) = accept(&listener);
        assert_eq!(request.method, "PUT");
        assert_eq!(request.target, "/u/2/upload/id");
        let mut contents = [0; FILE.len()];
        upload.read_exact(&mut contents).unwrap();
        assert_eq!(contents, FILE);
        uploaded.send(()).unwrap();
        hold_upload.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            upload.get_mut(),
            STANDARD.encode(hex(attachment::METADATA)).as_bytes(),
            "",
        );

        let mut file = download::expect(&listener, "DOWNLOAD_URL", "", "registered");
        reply(file.get_mut(), FILE, "Content-Type: image/png\r\n");
        let mut held = download::expect(&listener, "DOWNLOAD_URL", "", "registered");
        held.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhalf")
            .unwrap();
        download_started.send(()).unwrap();
        assert_eq!(
            held.read(&mut [0]).unwrap(),
            0,
            "cancel must close the response"
        );
        assert_eq!(
            poll.read(&mut [0]).unwrap(),
            0,
            "stop must close the account poll"
        );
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
    time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();

    let staged = control(&owner, "beginUploadTransfer", json!({"operationID":"stage",
        "conversationID":"space/one","metadata":{"name":"café .dat","contentType":"application/octet-stream",
        "byteSize":FILE.len()}})).await;
    let upload = staged["id"].as_str().unwrap();
    let part = json!({"transferID":upload,"offset":"0","count":FILE.len()});
    let (denied, body) = chunk(
        &owner,
        "writeTransferChunk",
        part.clone(),
        FILE,
        "different",
    )
    .await;
    assert_failure(denied, "notAuthorized");
    assert!(body.is_empty());
    let (write, body) = chunk(&owner, "writeTransferChunk", part, FILE, "session").await;
    assert_eq!(successful(write)["nextOffset"], "6");
    assert!(body.is_empty());
    let parameters = json!({"transferID":upload,"operationID":"final"});
    let finalization = owner
        .request(
            frame("finalizeUploadTransfer", "first", parameters.clone()),
            context("session"),
        )
        .unwrap();
    time::timeout(Duration::from_secs(5), uploading)
        .await
        .unwrap()
        .unwrap();
    let progress = control(&owner, "getUploadTransfer", json!({"transferID":upload})).await;
    assert_eq!(progress["phase"], "uploading");
    assert_eq!(progress["stagedBytes"], FILE.len());
    assert_eq!(progress["providerBytesSent"], FILE.len());
    let mut duplicate = owner
        .request(
            frame("finalizeUploadTransfer", "second", parameters.clone()),
            context("session"),
        )
        .unwrap();
    owner.control(|_| ()).unwrap(); // The second request is now registered with the waiter.
    assert!(duplicate.try_next().unwrap().is_none());
    complete.send(()).unwrap();
    let attachment = successful(receive(finalization).await);
    assert_eq!(attachment["id"], "native-upload");
    assert_eq!(successful(receive(duplicate).await), attachment);
    assert_eq!(
        control(&owner, "finalizeUploadTransfer", parameters).await,
        attachment
    );

    let file = begin_download(&owner, "file").await;
    let details = time::timeout(Duration::from_secs(5), async {
        loop {
            let status = control(&owner, "getDownloadTransfer", json!({"transferID":file})).await;
            if status["phase"] == "ready" {
                return status;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(details["byteSize"], FILE.len());
    let (receipt, body) = chunk(
        &owner,
        "readTransferChunk",
        json!({"transferID":file,"offset":"0","count":10}),
        &[],
        "session",
    )
    .await;
    assert_eq!(
        successful(receipt),
        json!({"transferID":file,"nextOffset":"6","isComplete":true})
    );
    assert_eq!(body, FILE);
    assert_eq!(
        control(&owner, "cancelTransfer", json!({"transferID":file})).await,
        json!({})
    );

    let cancelled = begin_download(&owner, "held").await;
    time::timeout(Duration::from_secs(5), downloading)
        .await
        .unwrap()
        .unwrap();
    let spool = directory.0.join(format!(".kibble-download-{cancelled}"));
    time::timeout(Duration::from_secs(5), async {
        while !spool.join("body").exists() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control(&owner, "cancelTransfer", json!({"transferID":cancelled})).await,
        json!({})
    );
    assert!(!spool.exists());
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

async fn begin_download(owner: &EmbeddedHost, id: &str) -> String {
    let started = control(
        owner,
        "beginDownloadTransfer",
        json!({"operationID":id,
        "selector":{"type":"attachment","id":download::TOKEN},"rendition":"file","maximumBytes":8}),
    )
    .await;
    assert_eq!(started["phase"], "fetching");
    started["id"].as_str().unwrap().into()
}

async fn control(owner: &EmbeddedHost, operation: &str, payload: Value) -> Value {
    successful(
        receive(
            owner
                .request(frame(operation, operation, payload), context("session"))
                .unwrap(),
        )
        .await,
    )
}

async fn chunk(
    owner: &EmbeddedHost,
    operation: &str,
    payload: Value,
    body: &[u8],
    session: &str,
) -> (ReplyResult, Vec<u8>) {
    let mut request = owner
        .binary_request(
            frame(operation, operation, payload),
            body.to_vec(),
            context(session),
        )
        .unwrap();
    let reply = time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(frame) = request.try_next().unwrap() {
                return frame.unwrap();
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let response = Response::decode(&reply.header).unwrap();
    assert_eq!(response.header.request_id, operation);
    (response.result, reply.body)
}

fn frame(operation: &str, id: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"header":{"version":{"major":1,"minor":0},"requestID":id,
        "accountID":"cache","accountRevision":"initial:cache"},"operation":operation,"payload":payload})).unwrap()
}
