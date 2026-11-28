use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_drafts::{bytes_field, draft, list_rpc, page_reply, wire_id},
    managed_history::wait_ready,
    managed_own_status::{boot, bootstrap, collect, live},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};
use std::string::ToString;

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];
const GROUP: &[u8] = b"\x0a\x05\x0a\x03one";
const UPLOAD: &[u8] = b"\x08\x0d\x52\x18\x0a\x06upload\x1a\x04a.md\x22\x08text/md!\xa0\x01\x01";
const CURSOR: &str = "next+queue/1";

#[tokio::test]
async fn scheduled_queue_lists_creates_edits_reschedules_sends_and_cancels_exact_records() {
    let directory = Directory::new();
    drop(directory.host());
    let file = json!({"id":"upload","name":"a.md","contentType":"text/md!"});
    let mut db = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    let at = now.timestamp() as f64;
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
    let first = now.timestamp() as u64 + 300;
    let second = first + 60;
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (held, inflight) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let mut stale = queue_rpc(&listener, false, None);
        let data = frame(&json!([[2,[[[{"6":[21],"8":[[{"12":89,"67":[[
            ["old",[["one"]]],null,null,null,null,null,1
        ]]}]]}]]]]]));
        write!(poll.get_mut(), "{:x}\r\n", data.len()).unwrap();
        poll.get_mut().write_all(&data).unwrap();
        poll.get_mut().write_all(b"\r\n").unwrap();
        held.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        page_reply(
            &mut stale,
            &[scheduled("old", None, "stale", first, &[], None)],
            None,
        );
        let mut anchored = UPLOAD.to_vec();
        number(&mut anchored, 3, 1);
        page_reply(
            &mut queue_rpc(&listener, false, None),
            &[scheduled(
                "remote",
                None,
                "fresh",
                first,
                &[&anchored],
                None,
            )],
            Some(CURSOR),
        );
        page_reply(
            &mut queue_rpc(&listener, false, Some(CURSOR)),
            &[],
            Some(CURSOR),
        );

        let (mut create, actual) = next_rpc_with_body(&listener, "create_unsent_message", AUTH);
        let new_id = posted_id(&actual, HEADER);
        assert_eq!(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&new_id)
                .unwrap()
                .len(),
            8
        );
        let mut created = scheduled(&new_id, None, "", first, &[UPLOAD], None);
        part(&mut created, 9, b"");
        assert_eq!(actual, write_request(HEADER, &created, None));
        write_reply(&mut create, &created);

        page_reply(&mut queue_rpc(&listener, true, None), &[], Some(CURSOR));
        page_reply(
            &mut queue_rpc(&listener, true, Some(CURSOR)),
            &[created],
            None,
        );
        let (mut edit, actual) = next_rpc_with_body(&listener, "update_unsent_message", AUTH);
        let mut patch = Vec::new();
        part(&mut patch, 1, &wire_id(&new_id, None));
        part(&mut patch, 4, b"caption");
        part(&mut patch, 5, UPLOAD);
        assert_eq!(
            actual,
            write_request(HEADER, &patch, Some(&[16, 4, 16, 5, 24, 0]))
        );
        reply(edit.get_mut(), &[], "");
        let edited = scheduled(&new_id, None, "caption", first, &[UPLOAD], None);
        page_reply(
            &mut queue_rpc(&listener, true, None),
            &[edited.clone()],
            None,
        );

        page_reply(&mut queue_rpc(&listener, true, None), &[edited], None);
        let (mut move_record, actual) =
            next_rpc_with_body(&listener, "update_unsent_message", AUTH);
        let mut patch = Vec::new();
        part(&mut patch, 1, &wire_id(&new_id, None));
        part(&mut patch, 8, &delivery(second));
        assert_eq!(actual, write_request(HEADER, &patch, Some(&mask(&[]))));
        let moved = scheduled(&new_id, None, "caption", second, &[UPLOAD], None);
        write_reply(&mut move_record, &moved);

        page_reply(&mut queue_rpc(&listener, true, None), &[moved], None);
        let (mut send, actual) = next_rpc_with_body(&listener, "create_topic", AUTH);
        assert_eq!(actual, send_request(&new_id, None, "caption", &[UPLOAD]));
        reply(send.get_mut(), &posted(&new_id, None), "");

        let cancelled = scheduled("cancel-id", Some("thread"), "cancel", first, &[], None);
        for (id, accepted) in [("cancel-id", true), ("uncertain-id", false)] {
            let row = if accepted {
                cancelled.clone()
            } else {
                scheduled(id, Some("thread"), "never-confirmed", first, &[], None)
            };
            page_reply(&mut queue_rpc(&listener, true, None), &[row], None);
            let (mut cancel, actual) = next_rpc_with_body(&listener, "delete_unsent_message", AUTH);
            assert_eq!(
                actual,
                write_request(HEADER, &wire_id(id, Some("thread")), None)
            );
            reply(
                cancel.get_mut(),
                if accepted { &[10, 2, 8, 21] } else { &[] },
                "",
            );
        }
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16), async {
        wait_ready(&owner).await;
        let stream = live(&owner);
        let pending = ask(&owner, "getScheduledMessages", "queue", json!({}));
        inflight.await.unwrap();
        let mut events = Vec::new();
        loop {
            collect(&stream, &mut events);
            if events.iter().any(|event| event["change"]["scheduled"] == true) { break; }
            time::sleep(Duration::from_millis(5)).await;
        }
        release.send(()).unwrap();
        let page = successful(receive(pending).await);
        assert_eq!(page["messages"][0]["body"]["text"], "fresh");
        assert_eq!(page["messages"][0]["attachmentNames"], json!(["a.md"]));
        assert_eq!(page["messages"][0]["canEditBody"], false);
        assert!(!page.to_string().contains("upload"));
        assert_eq!(page["nextCursor"], CURSOR);
        assert_failure(receive(ask(&owner,"getScheduledMessages","repeat",json!({"cursor":CURSOR}))).await, "providerFailure");

        let mut invalid_file = file.clone();
        invalid_file["id"] = json!("not-issued");
        assert_failure(receive(ask(&owner,"scheduleMessage","not-issued",
            json!({"conversation":"space/one","body":{"text":""},"deliveryTime":date(first),"attachments":[invalid_file]}))).await, "notAuthorized");
        let create = || ask(&owner,"scheduleMessage","create",
            json!({"conversation":"space/one","body":{"text":""},"deliveryTime":date(first),"attachments":[file]}));
        let queued = successful(receive(create()).await);
        assert_eq!(queued["body"]["text"], "");
        assert_eq!(queued["attachmentNames"], json!(["a.md"]));
        assert_eq!(queued["canEditBody"], true);
        assert_eq!(successful(receive(create()).await), queued);
        let address = queued["id"].clone();
        let edited = successful(receive(ask(&owner, "editScheduledMessage", "edit",
            json!({"address":address,"body":{"text":"caption"}}))).await);
        assert_eq!(edited["id"], address);
        assert_eq!(edited["body"]["text"], "caption");
        assert_eq!(edited["attachmentNames"], json!(["a.md"]));
        let moved = successful(receive(ask(&owner,"rescheduleMessage","move",
            json!({"address":address,"deliveryTime":date(second)}))).await);
        assert_eq!(moved["deliveryTime"], date(second));
        assert_eq!(moved["body"]["text"], "caption");
        assert_eq!(successful(receive(ask(&owner,"sendScheduledMessageNow","send",json!({"address":address}))).await), json!({}));
        for _ in 0..2 {
            assert_eq!(successful(receive(ask(&owner,"cancelScheduledMessage","cancel",
                json!({"address":{"conversation":"space/one","thread":"thread","queueID":"cancel-id"}}))).await), json!({}));
        }
        for _ in 0..2 {
            assert_failure(receive(ask(&owner,"cancelScheduledMessage","unknown",
                json!({"address":{"conversation":"space/one","thread":"thread","queueID":"uncertain-id"}}))).await, "operationUnknown");
        }
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn scheduled_draft_conversion_and_forwarding_use_the_provider_owned_identities() {
    let directory = Directory::new();
    drop(directory.host());
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    let first = now.timestamp() as u64 + 300;
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, true, &[world_item("one", 30, false)]);
        let thread = Some("thread");
        page_reply(
            &mut list_rpc(&listener, Some(thread), None),
            &[draft("existing", thread, "old", "newer", 2)],
            None,
        );
        page_reply(
            &mut list_rpc(&listener, Some(thread), None),
            &[draft("existing", thread, "old", "observed", 2)],
            None,
        );
        let (mut convert, actual) = next_rpc_with_body(&listener, "update_unsent_message", AUTH);
        let converted = scheduled("existing", thread, "queued", first, &[], None);
        assert_eq!(
            actual,
            write_request(HEADER, &converted, Some(&mask(&[4, 5, 6, 7])))
        );
        write_reply(&mut convert, &converted);
        page_reply(&mut list_rpc(&listener, Some(thread), None), &[], None);

        page_reply(&mut queue_rpc(&listener, true, None), &[converted], None);
        let (mut send, actual) = next_rpc_with_body(&listener, "create_message", AUTH);
        assert_eq!(actual, send_request("existing", thread, "queued", &[]));
        reply(send.get_mut(), &posted("existing", thread), "");

        let (mut lookup, actual) = next_rpc_with_body(&listener, "list_messages", AUTH);
        let mut expected = Vec::new();
        part(&mut expected, 1, &parent("source-thread"));
        number(&mut expected, 2, 500);
        part(&mut expected, 100, HEADER);
        assert_eq!(actual, expected);
        let original = message_id("source-thread", "original");
        let mut message = Vec::new();
        part(&mut message, 1, &original);
        number(&mut message, 3, 1_790_000_000_123_456);
        let mut response = Vec::new();
        part(&mut response, 1, &message);
        reply(lookup.get_mut(), &response, "");

        let (mut schedule, actual) = next_rpc_with_body(&listener, "create_unsent_message", AUTH);
        let mut forward_header = HEADER.to_vec();
        part(&mut forward_header, 5, &[168, 3, 2]);
        let queue = posted_id(&actual, &forward_header);
        let mut reference = Vec::new();
        part(&mut reference, 1, &original);
        number(&mut reference, 2, 1_790_000_000_123_456);
        number(&mut reference, 15, 2);
        let mut row = scheduled(&queue, None, "", first, &[], Some(&reference));
        part(&mut row, 9, b"");
        assert_eq!(actual, write_request(&forward_header, &row, None));
        write_reply(&mut schedule, &row);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(16),async {
        wait_ready(&owner).await;
        let draft = json!({"id":{"address":{"conversation":"space/one","thread":"thread"},"record":"existing"},
            "body":{"text":"old"},"changeToken":"observed","canRestore":true});
        let conversion = |id| ask(&owner,"scheduleMessage",id,
            json!({"conversation":"space/one","thread":"thread","body":{"text":"queued"},"deliveryTime":date(first),"draft":draft}));
        assert_failure(receive(conversion("stale")).await,"operationConflict");
        let queued = successful(receive(conversion("convert")).await);
        assert_eq!(queued["id"],json!({"conversation":"space/one","thread":"thread","queueID":"existing"}));
        assert_eq!(successful(receive(ask(&owner,"sendScheduledMessageNow","send-reply",json!({"address":queued["id"]}))).await),json!({}));

        let forwarded = successful(receive(ask(&owner,"scheduleMessage","forward",
            json!({"conversation":"space/one","body":{"text":"","content":{"forwardSource":{
                "id":"original","conversation":"space/one","thread":"source-thread","isDeleted":false
            }}},"deliveryTime":date(first)}))).await);
        assert_eq!(forwarded["isForward"], true);
        assert_eq!(forwarded["body"], json!({"text":""}));
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn ask(owner: &EmbeddedHost, name: &str, id: &str, mut value: Value) -> PendingRequest {
    if name != "getScheduledMessages" {
        value["operationID"] = json!(id);
    }
    submit_control(owner, id, name, value, context("session"))
}

fn date(seconds: u64) -> String {
    DateTime::<Utc>::from_timestamp(seconds as i64, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn queue_rpc(listener: &TcpListener, scoped: bool, cursor: Option<&str>) -> BufReader<TcpStream> {
    let (socket, actual) = next_rpc_with_body(listener, "list_unsent_messages", AUTH);
    let mut options = vec![40, 30];
    if let Some(cursor) = cursor {
        part(&mut options, 6, cursor.as_bytes());
    }
    let mut scope = Vec::new();
    if scoped {
        part(&mut scope, 1, GROUP);
    }
    scope.extend([24, 1, 40, 1]);
    let mut expected = Vec::new();
    part(&mut expected, 1, HEADER);
    part(&mut expected, 2, &options);
    part(&mut expected, 3, &scope);
    assert_eq!(actual, expected);
    socket
}

fn scheduled(
    id: &str,
    thread: Option<&str>,
    text: &str,
    time: u64,
    uploads: &[&[u8]],
    reference: Option<&[u8]>,
) -> Vec<u8> {
    let mut row = Vec::new();
    part(&mut row, 1, &wire_id(id, thread));
    part(&mut row, 4, text.as_bytes());
    for upload in uploads {
        part(&mut row, 5, upload);
    }
    if let Some(reference) = reference {
        part(&mut row, 6, reference);
    }
    number(&mut row, 7, 1);
    part(&mut row, 8, &delivery(time));
    row
}

fn delivery(time: u64) -> Vec<u8> {
    let mut stamp = Vec::new();
    number(&mut stamp, 1, time);
    number(&mut stamp, 2, 0);
    let mut delivery = Vec::new();
    part(&mut delivery, 1, &stamp);
    delivery
}

fn mask(fields: &[u64]) -> Vec<u8> {
    let mut mask = vec![10, 8, 8, 8, 18, 4, 16, 1, 24, 0];
    for field in fields {
        number(&mut mask, 2, *field);
    }
    number(&mut mask, 3, 0);
    mask
}

fn write_request(header: &[u8], row: &[u8], mask: Option<&[u8]>) -> Vec<u8> {
    let mut request = Vec::new();
    part(&mut request, 1, header);
    part(&mut request, 2, row);
    if let Some(mask) = mask {
        part(&mut request, 3, mask);
    }
    request
}

fn write_reply(socket: &mut BufReader<TcpStream>, row: &[u8]) {
    let mut response = Vec::new();
    part(&mut response, 1, row);
    part(&mut response, 2, &[8, 21]);
    reply(socket.get_mut(), &response, "");
}

fn posted_id(mut request: &[u8], header: &[u8]) -> String {
    assert_eq!(bytes_field(&mut request, 1), header);
    let mut row = bytes_field(&mut request, 2);
    let mut id = bytes_field(&mut row, 1);
    std::str::from_utf8(bytes_field(&mut id, 1)).unwrap().into()
}

fn parent(thread: &str) -> Vec<u8> {
    let mut topic = Vec::new();
    part(&mut topic, 2, thread.as_bytes());
    part(&mut topic, 3, GROUP);
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic);
    parent
}

fn message_id(thread: &str, id: &str) -> Vec<u8> {
    let mut message = Vec::new();
    part(&mut message, 1, &parent(thread));
    part(&mut message, 2, id.as_bytes());
    message
}

fn posted(id: &str, thread: Option<&str>) -> Vec<u8> {
    let address = if let Some(thread) = thread {
        message_id(thread, id)
    } else {
        let mut topic = Vec::new();
        part(&mut topic, 2, id.as_bytes());
        part(&mut topic, 3, GROUP);
        topic
    };
    let mut row = Vec::new();
    part(&mut row, 1, &address);
    let mut reply = Vec::new();
    part(&mut reply, 1, &row);
    reply
}

fn send_request(id: &str, thread: Option<&str>, text: &str, uploads: &[&[u8]]) -> Vec<u8> {
    let mut request = Vec::new();
    let mut info = vec![8, 1];
    part(&mut info, 5, &wire_id(id, thread));
    if let Some(thread) = thread {
        part(&mut request, 1, &parent(thread));
    }
    part(&mut request, 2, text.as_bytes());
    for upload in uploads {
        part(&mut request, 3, upload);
    }
    if thread.is_some() {
        part(&mut request, 6, id.as_bytes());
        part(&mut request, 7, &info);
    } else {
        part(&mut request, 5, GROUP);
        part(&mut request, 7, id.as_bytes());
        number(&mut request, 8, 1);
        part(&mut request, 9, &info);
    }
    part(&mut request, 100, HEADER);
    request
}
