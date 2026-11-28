use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_history::wait_ready,
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::service_wire::host::{
    LiveEventStream,
    runtime::{EmbeddedHost, PendingRequest},
};
use prost_reflect::prost::encoding::{decode_key, decode_varint};
use std::string::ToString;

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const GROUP: &[u8] = b"\x0a\x05\x0a\x03one";
const DRAFT: &str = "draft-id";
const CURSOR: &str = "opaque+cursor/1";

#[tokio::test]
async fn synced_draft_pages_respect_composer_scopes_and_live_invalidations() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (started, held) = oneshot::channel();
    let (resume, release) = mpsc::channel();
    let (preview_read, wait_for_preview) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut stale = list_rpc(&listener, Some(Some("thread")), None);
        send(&mut poll, 2, event(21, 89, Some(2), Some("thread")));
        started.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        page_reply(
            &mut stale,
            &[draft(DRAFT, Some("thread"), "stale", "stale-token", 2)],
            None,
        );
        page_reply(
            &mut list_rpc(&listener, Some(Some("thread")), None),
            &[draft(DRAFT, Some("thread"), "current", "current-token", 2)],
            Some(CURSOR),
        );
        page_reply(
            &mut list_rpc(&listener, Some(Some("thread")), Some(CURSOR)),
            &[],
            Some(CURSOR),
        );
        page_reply(
            &mut list_rpc(&listener, Some(None), None),
            &[draft(DRAFT, Some("other"), "wrong scope", "token", 2)],
            None,
        );
        page_reply(
            &mut list_rpc(&listener, None, None),
            &[draft(DRAFT, None, "scheduled", "token", 1)],
            None,
        );
        let unsupported_format = [8, 8, 16, 0, 24, 4, 66, 2, 8, 9];
        let mut preview = draft(DRAFT, None, "preview", "token", 2);
        part(&mut preview, 5, &unsupported_format);
        page_reply(&mut list_rpc(&listener, None, None), &[preview], None);
        wait_for_preview
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        send(&mut poll, 3, event(22, 89, Some(1), None));
        send(&mut poll, 4, event(23, 88, None, None));
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        let pending = read(&owner, address(Some("thread")), None);
        held.await.unwrap();
        let mut events = Vec::new();
        wait_for_events(&stream, &mut events, 1).await;
        resume.send(()).unwrap();
        let page = successful(receive(pending).await);
        assert_eq!(page["nextCursor"], CURSOR);
        assert_eq!(page["drafts"][0]["body"]["text"], "current");
        assert_eq!(page["drafts"][0]["changeToken"], "current-token");
        assert_eq!(page["drafts"][0]["modifiedAt"], "2026-09-21T14:13:20.123Z");
        for (scope, cursor) in [
            (address(Some("thread")), Some(CURSOR)),
            (address(None), None),
            (Value::Null, None),
        ] {
            assert_failure(
                receive(read(&owner, scope, cursor)).await,
                "providerFailure",
            );
        }
        let page = successful(receive(read(&owner, Value::Null, None)).await);
        assert_eq!(page["drafts"][0]["body"]["text"], "preview");
        assert_eq!(page["drafts"][0]["canRestore"], false);
        preview_read.send(()).unwrap();
        wait_for_events(&stream, &mut events, 3).await;
        let drafts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "unsentMessagesChanged")
            .map(|event| &event["change"])
            .collect();
        assert_eq!(
            drafts,
            [
                &json!({"address":address(Some("thread")),"drafts":true,"scheduled":false}),
                &json!({"address":address(None),"drafts":true,"scheduled":true}),
                &json!({"address":address(None),"drafts":true,"scheduled":true}),
            ]
        );
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn synced_draft_writes_require_the_observed_version_and_remember_the_outcome() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        current_reply(&listener, None);
        let (mut create, id, token) = save_rpc(&listener, None, "first");
        let first = draft(&id, None, "first", &token, 2);
        let mut echo = Vec::new();
        part(&mut echo, 1, &first);
        part(&mut echo, 2, &[8, 22]);
        reply(create.get_mut(), &echo, "");

        // A stale write and a no-op each fetch the current version without a write RPC.
        current_reply(&listener, Some(first.clone()));
        current_reply(&listener, Some(first.clone()));

        current_reply(&listener, Some(first));
        let (mut edit, _, edited_token) = save_rpc(&listener, Some(&id), "updated");
        reply(edit.get_mut(), &[], "");
        let updated = draft(&id, None, "updated", &edited_token, 2);
        current_reply(&listener, Some(updated.clone()));

        current_reply(&listener, Some(updated.clone()));
        let (mut delete, actual) = next_rpc_with_body(&listener, "delete_unsent_message", AUTH);
        let mut expected = Vec::new();
        part(&mut expected, 1, HEADER);
        part(&mut expected, 2, &wire_id(&id, None));
        assert_eq!(actual, expected);
        reply(delete.get_mut(), &[], "");
        current_reply(&listener, None);

        current_reply(&listener, None);
        let (mut unknown, _, _) = save_rpc(&listener, None, "unconfirmed");
        reply(unknown.get_mut(), &[], "");
        current_reply(&listener, None);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let created_operation = operation();
        let first_body = json!({"text":"first","content":{"formatting":[{"style":"bold","start":0,"length":5}]}});
        let create = || write(&owner, &created_operation, Value::Null, first_body.clone());
        assert_failure(receive(write(&owner, "legacy", Value::Null, first_body.clone())).await, "invalidRequest");
        let created = successful(receive(create()).await);
        assert_eq!(created["applied"], true);
        assert_eq!(created["current"]["body"], first_body);
        assert_eq!(successful(receive(create()).await), created);
        assert_failure(
            receive(write(&owner, &created_operation, Value::Null, json!({"text":"different"}))).await,
            "operationConflict",
        );

        let first = created["current"].clone();
        let mut stale = first.clone();
        stale["changeToken"] = json!("not-current");
        let conflict = successful(receive(write(&owner, &operation(), stale, json!({"text":"different"}))).await);
        assert_eq!(conflict, json!({"applied":false,"current":first}));
        let same = successful(receive(write(&owner, &operation(), first.clone(), first_body)).await);
        assert_eq!(same, created);

        let updated = successful(receive(write(&owner, &operation(), first.clone(), json!({"text":"updated"}))).await);
        assert_eq!(updated["applied"], true);
        assert_eq!(updated["current"]["id"], first["id"]);
        assert_ne!(updated["current"]["changeToken"], first["changeToken"]);
        assert_eq!(updated["current"]["body"], json!({"text":"updated"}));

        let clear_id = operation();
        let clear = || write(&owner, &clear_id, updated["current"].clone(), Value::Null);
        let cleared = successful(receive(clear()).await);
        assert_eq!(cleared, json!({"applied":true}));
        assert_eq!(successful(receive(clear()).await), cleared);
        let unknown_id = operation();
        for _ in 0..2 {
            assert_failure(receive(write(&owner, &unknown_id, Value::Null, json!({"text":"unconfirmed"}))).await,
                "operationUnknown");
        }
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn saved_draft_sends_confirm_consumption_separately_from_the_post() {
    let directory = Directory::new();
    drop(directory.host());
    let file = json!({"id":"upload","name":"note.txt","contentType":"text/plain"});
    let mut db = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
    let at: DateTime<Utc> = std::time::SystemTime::now().into();
    let at = at.timestamp() as f64;
    db.write(|storage| {
        storage.remember_upload(
            b"upload",
            b"space/one",
            &serde_json::to_vec(&file).unwrap(),
            at,
            at + 120.0,
        )
    })
    .unwrap();
    drop(db);
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let old = draft(DRAFT, None, "saved body", "observed", 2);
        current_reply(&listener, Some(old.clone()));
        let mut root = send_rpc(&listener, "root", None, true, false);
        reply(root.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
        current_reply(&listener, None);

        let current = draft(DRAFT, None, "changed body", "changed", 2);
        current_reply(&listener, Some(current));
        let mut stale = send_rpc(&listener, "stale", None, false, false);
        reply(stale.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");

        let thread = Some("thread");
        let current = draft(DRAFT, thread, "saved body", "observed", 2);
        page_reply(
            &mut list_rpc(&listener, Some(thread), None),
            &[current],
            None,
        );
        let mut caption = send_rpc(&listener, "attachment", thread, true, true);
        reply(caption.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
        // A post is accepted even if it does not remove the original draft.
        let changed = draft(DRAFT, thread, "kept after send", "kept", 2);
        page_reply(
            &mut list_rpc(&listener, Some(thread), None),
            &[changed],
            None,
        );

        current_reply(&listener, Some(old.clone()));
        let mut without_proof = send_rpc(&listener, "no-proof", None, true, false);
        reply(without_proof.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
        let mut malformed = list_rpc(&listener, Some(None), None);
        reply(malformed.get_mut(), &[], "");

        current_reply(&listener, Some(old));
        let mut uncertain = send_rpc(&listener, "uncertain", None, true, false);
        reply(uncertain.get_mut(), &[], "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let capabilities = successful(
            receive(submit_control(
                &owner,
                "capabilities",
                "getCapabilities",
                json!({}),
                context("session"),
            ))
            .await,
        );
        assert!(
            capabilities["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("sendSavedDraft"))
        );
        assert!(
            capabilities["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("sendSavedDraftWithAttachments"))
        );

        let mut wrong = observed_draft(Some("different"));
        assert_failure(
            receive(send_draft(&owner, "wrong", None, wrong.clone(), json!([]))).await,
            "invalidRequest",
        );
        wrong["id"]["address"] = address(None);
        wrong["canRestore"] = json!(false);
        assert_failure(
            receive(send_draft(&owner, "unrestorable", None, wrong, json!([]))).await,
            "invalidRequest",
        );
        let mut unissued = file.clone();
        unissued["id"] = json!("missing-upload");
        assert_failure(
            receive(send_draft(
                &owner,
                "unissued",
                None,
                observed_draft(None),
                json!([unissued]),
            ))
            .await,
            "notAuthorized",
        );

        for (id, thread, uploaded, consumed) in [
            ("root", None, json!([]), true),
            ("stale", None, json!([]), false),
            ("attachment", Some("thread"), json!([file]), false),
            ("no-proof", None, json!([]), false),
        ] {
            let snapshot = observed_draft(thread);
            let send = || send_draft(&owner, id, thread, snapshot.clone(), uploaded.clone());
            let receipt = successful(receive(send()).await);
            assert_eq!(receipt["state"], "succeeded");
            assert_eq!(receipt["result"], json!({"draftConsumed":consumed}));
            assert_eq!(successful(receive(send()).await), receipt);
        }
        let mut changed = observed_draft(None);
        changed["changeToken"] = json!("other");
        assert_failure(
            receive(send_draft(&owner, "root", None, changed, json!([]))).await,
            "operationConflict",
        );
        let uncertain = || send_draft(&owner, "uncertain", None, observed_draft(None), json!([]));
        assert_failure(receive(uncertain()).await, "operationUnknown");
        let receipt = successful(
            receive(submit_control(
                &owner,
                "read-uncertain",
                "getOperation",
                json!({"operationID":"uncertain"}),
                context("session"),
            ))
            .await,
        );
        assert_eq!(receipt["state"], "unknown");
        assert!(receipt["result"].is_null());
        assert_failure(receive(uncertain()).await, "operationUnknown");
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn observed_draft(thread: Option<&str>) -> Value {
    json!({"id":{"address":address(thread),"record":DRAFT},"canRestore":true,
        "body":{"text":"saved body"},"changeToken":"observed"})
}

fn send_draft(
    owner: &EmbeddedHost,
    id: &str,
    thread: Option<&str>,
    draft: Value,
    files: Value,
) -> PendingRequest {
    let command = json!({"type":"sendMessage","text":"body to send",
        "localID":format!("local-{id}"),"conversationID":"space/one","threadID":thread,
        "attachments":files});
    submit_control(
        owner,
        id,
        "sendCommand",
        json!({"operationID":id,"command":command,"draft":draft}),
        context("session"),
    )
}

fn send_rpc(
    listener: &TcpListener,
    id: &str,
    thread: Option<&str>,
    linked: bool,
    attached: bool,
) -> BufReader<TcpStream> {
    let method = if thread.is_some() {
        "create_message"
    } else {
        "create_topic"
    };
    let (socket, actual) = next_rpc_with_body(listener, method, AUTH);
    let mut expected = Vec::new();
    let mut info = vec![8, 1];
    if linked {
        part(&mut info, 5, &wire_id(DRAFT, thread));
    }
    if let Some(thread) = thread {
        let mut topic = Vec::new();
        part(&mut topic, 2, thread.as_bytes());
        part(&mut topic, 3, GROUP);
        let mut parent = Vec::new();
        part(&mut parent, 4, &topic);
        part(&mut expected, 1, &parent);
    }
    part(&mut expected, 2, b"body to send");
    if attached {
        let mut upload = Vec::new();
        part(&mut upload, 1, b"upload");
        part(&mut upload, 3, b"note.txt");
        part(&mut upload, 4, b"text/plain");
        let mut annotation = vec![8, 13];
        part(&mut annotation, 10, &upload);
        number(&mut annotation, 20, 1);
        part(&mut expected, 3, &annotation);
    }
    part(&mut expected, 4, format!("local-{id}").as_bytes());
    if thread.is_some() {
        part(&mut expected, 7, &info);
    } else {
        part(&mut expected, 5, GROUP);
        number(&mut expected, 8, 1);
        part(&mut expected, 9, &info);
    }
    part(&mut expected, 100, HEADER);
    assert_eq!(actual, expected);
    socket
}

fn address(thread: Option<&str>) -> Value {
    let mut address = json!({"conversation":"space/one"});
    if let Some(thread) = thread {
        address["thread"] = json!(thread);
    }
    address
}

fn operation() -> String {
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    format!(
        "op1:{}:{}",
        now.timestamp_millis(),
        uuid::Uuid::new_v4().to_string().to_ascii_uppercase()
    )
}

fn read(owner: &EmbeddedHost, scope: Value, cursor: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        "drafts",
        "getSyncedDrafts",
        json!({"address":scope,"cursor":cursor}),
        context("session"),
    )
}

fn write(owner: &EmbeddedHost, id: &str, previous: Value, body: Value) -> PendingRequest {
    submit_control(
        owner,
        id,
        "writeSyncedDraft",
        json!({"operationID":id,"change":{"address":address(None),"previous":previous,"body":body}}),
        context("session"),
    )
}

async fn wait_for_events(stream: &LiveEventStream, events: &mut Vec<Value>, count: usize) {
    loop {
        collect(stream, events);
        if events
            .iter()
            .filter(|row| row["type"] == "unsentMessagesChanged")
            .count()
            >= count
        {
            break;
        }
        time::sleep(Duration::from_millis(5)).await;
    }
}

fn event(revision: i64, tag: i64, kind: Option<i64>, topic: Option<&str>) -> Value {
    let record = json!([
        [DRAFT, [["one"]], topic],
        null,
        null,
        null,
        null,
        null,
        kind
    ]);
    json!([[[{"6":[revision],"8":[[{"12":tag,"67":[record]}]]}]]])
}

fn send(poll: &mut BufReader<TcpStream>, aid: i64, event: Value) {
    let body = frame(&json!([[aid, event]]));
    write!(poll.get_mut(), "{:x}\r\n", body.len()).unwrap();
    poll.get_mut().write_all(&body).unwrap();
    poll.get_mut().write_all(b"\r\n").unwrap();
}

pub(super) fn list_rpc(
    listener: &TcpListener,
    scope: Option<Option<&str>>,
    cursor: Option<&str>,
) -> BufReader<TcpStream> {
    let (socket, actual) = next_rpc_with_body(listener, "list_unsent_messages", AUTH);
    let mut options = vec![40, 30];
    if let Some(cursor) = cursor {
        part(&mut options, 6, cursor.as_bytes());
    }
    let mut target = Vec::new();
    if let Some(scope) = scope {
        part(&mut target, 1, GROUP);
        if let Some(thread) = scope {
            let mut topic = Vec::new();
            part(&mut topic, 2, thread.as_bytes());
            part(&mut topic, 3, GROUP);
            part(&mut target, 2, &topic);
        }
    }
    target.extend([24, 2, 40, 0]);
    if scope == Some(None) {
        target.extend([48, 1]);
    }
    let mut expected = Vec::new();
    part(&mut expected, 1, HEADER);
    part(&mut expected, 2, &options);
    part(&mut expected, 3, &target);
    assert_eq!(actual, expected);
    socket
}

pub(super) fn page_reply(
    socket: &mut BufReader<TcpStream>,
    rows: &[Vec<u8>],
    cursor: Option<&str>,
) {
    let mut answer = Vec::new();
    for row in rows {
        part(&mut answer, 1, row);
    }
    part(&mut answer, 2, &[8, 21]);
    if let Some(cursor) = cursor {
        part(&mut answer, 3, cursor.as_bytes());
    }
    reply(socket.get_mut(), &answer, "");
}

fn current_reply(listener: &TcpListener, current: Option<Vec<u8>>) {
    page_reply(
        &mut list_rpc(listener, Some(None), None),
        current.as_slice(),
        None,
    );
}

pub(super) fn wire_id(id: &str, thread: Option<&str>) -> Vec<u8> {
    let mut output = Vec::new();
    part(&mut output, 1, id.as_bytes());
    part(&mut output, 2, GROUP);
    if let Some(thread) = thread {
        part(&mut output, 3, thread.as_bytes());
    }
    output
}

pub(super) fn draft(id: &str, thread: Option<&str>, body: &str, token: &str, kind: u64) -> Vec<u8> {
    let mut row = Vec::new();
    part(&mut row, 1, &wire_id(id, thread));
    let mut stamp = Vec::new();
    number(&mut stamp, 1, 1_790_000_000);
    number(&mut stamp, 2, 123_000_000);
    part(&mut row, 3, &stamp);
    part(&mut row, 4, body.as_bytes());
    if body == "first" {
        part(&mut row, 5, &[8, 8, 16, 0, 24, 5, 66, 2, 8, 1]);
    }
    number(&mut row, 7, kind);
    part(&mut row, 9, token.as_bytes());
    row
}

fn save_rpc(
    listener: &TcpListener,
    existing: Option<&str>,
    text: &str,
) -> (BufReader<TcpStream>, String, String) {
    let method = if existing.is_some() {
        "update_unsent_message"
    } else {
        "create_unsent_message"
    };
    let (socket, actual) = next_rpc_with_body(listener, method, AUTH);
    let mut rpc = actual.as_slice();
    assert_eq!(bytes_field(&mut rpc, 1), HEADER);
    let mut row = bytes_field(&mut rpc, 2);
    let id = std::str::from_utf8(bytes_field(&mut bytes_field(&mut row, 1), 1)).unwrap();
    if let Some(current) = existing {
        assert_eq!(id, current);
    } else {
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(id)
                .unwrap()
                .len(),
            8
        );
    }
    assert_eq!(bytes_field(&mut row, 4), text.as_bytes());
    if text == "first" {
        assert_eq!(bytes_field(&mut row, 5), &[8, 8, 16, 0, 24, 5, 66, 2, 8, 1]);
    }
    if existing.is_none() {
        assert_eq!(decode_varint(&mut row).unwrap(), 56);
        assert_eq!(decode_varint(&mut row).unwrap(), 2);
    } else {
        assert_eq!(
            bytes_field(&mut rpc, 3),
            &[16, 4, 16, 5, 16, 6, 16, 9, 24, 0]
        );
    }
    let token = std::str::from_utf8(bytes_field(&mut row, 9)).unwrap();
    assert!(uuid::Uuid::parse_str(token).is_ok());
    assert!(row.is_empty() && rpc.is_empty());
    (socket, id.into(), token.into())
}

pub(super) fn bytes_field<'a>(body: &mut &'a [u8], expected: u32) -> &'a [u8] {
    let (field, kind) = decode_key(body).unwrap();
    assert_eq!(field, expected);
    assert_eq!(
        kind,
        prost_reflect::prost::encoding::WireType::LengthDelimited
    );
    let len = decode_varint(body).unwrap() as usize;
    let (part, remaining) = body.split_at(len);
    *body = remaining;
    part
}
