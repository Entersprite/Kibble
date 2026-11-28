use super::*;
use crate::service_wire::host::GoogleRecoveryTarget;

// Generated with Swift's ListMessagesRequest and SendRequests using a
// synthetic source with a provider edit and an issued attachment.
const VERIFY: &str =
    "0a1c221a120d736f757263652d7468726561641a090a070a056f7468657210f403a206091003188acdff8e8347";
const SOURCE: &str = "0ad2010a2e0a1c221a120d736f757263652d7468726561641a090a070a056f74686572120e736f757263652d6d65737361676512430a060a047065657212132020566572696669656420417574686f7220201a2468747470733a2f2f696d616765732e6578616d706c652e746573742f706f72747261697418c0849fd1edff960320c7e8a5d1edff9603521956657269666965642070726f766964657220636f6e74656e745a2e080d52270a0e76657269666965642d73706f6f6c1a0a736f757263652e706e672209696d6167652f706e67a00101";
const DELETED: &str = "0adb010a2e0a1c221a120d736f757263652d7468726561641a090a070a056f74686572120e736f757263652d6d65737361676512430a060a047065657212132020566572696669656420417574686f7220201a2468747470733a2f2f696d616765732e6578616d706c652e746573742f706f72747261697418c0849fd1edff960320c7e8a5d1edff96034087ede2d1edff9603521956657269666965642070726f766964657220636f6e74656e745a2e080d52270a0e76657269666965642d73706f6f6c1a0a736f757263652e706e672209696d6167652f706e67a00101";
const SYSTEM: &str = "0ad5010a2e0a1c221a120d736f757263652d7468726561641a090a070a056f74686572120e736f757263652d6d65737361676512430a060a047065657212132020566572696669656420417574686f7220201a2468747470733a2f2f696d616765732e6578616d706c652e746573742f706f72747261697418c0849fd1edff960320c7e8a5d1edff9603521956657269666965642070726f766964657220636f6e74656e745a2e080d52270a0e76657269666965642d73706f6f6c1a0a736f757263652e706e672209696d6167652f706e67a00101e00102";
const WRONG: &str = "0ad0010a2c0a1a2218120d736f757263652d7468726561641a070a050a036f6e65120e736f757263652d6d65737361676512430a060a047065657212132020566572696669656420417574686f7220201a2468747470733a2f2f696d616765732e6578616d706c652e746573742f706f72747261697418c0849fd1edff960320c7e8a5d1edff9603521956657269666965642070726f766964657220636f6e74656e745a2e080d52270a0e76657269666965642d73706f6f6c1a0a736f757263652e706e672209696d6167652f706e67a00101";
const TOPIC: &str = "1215466f7277617264656420776974682061206e6f7465220e6e61746976652d666f72776172642a070a050a036f6e6540014a3f08011a3b0a2e0a1c221a120d736f757263652d7468726561641a090a070a056f74686572120e736f757263652d6d65737361676510c7e8a5d1edff96032002a2060e1003188acdff8e83472a03a80302";
const REPLY: &str = "0a1f221d121264657374696e6174696f6e2d7468726561641a070a050a036f6e651215466f7277617264656420776974682061206e6f746522146e61746976652d7265706c792d666f72776172643a3f08011a3b0a2e0a1c221a120d736f757263652d7468726561641a090a070a056f74686572120e736f757263652d6d65737361676510c7e8a5d1edff96032002a2060e1003188acdff8e83472a03a80302";

#[tokio::test]
async fn verifies_outgoing_forwards_and_completes_the_owned_sparse_echo_before_receipt() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    host.borrow_mut()
        .commit_provider(
            &provider,
            &ProviderDelivery {
                id: "baseline",
                events: &[],
                previous_checkpoint: None,
                checkpoint: Some(recovery::CURSOR),
                is_live: false,
            },
            now(),
        )
        .unwrap();
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = session(&host, &provider);
    let (_stop, signals) = signals();
    let (submitted, seen) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "list_messages",
            "AUTH=original",
            VERIFY,
            &hex(SOURCE),
        );
        let (mut send, body) = next_rpc_with_body(&listener, "create_topic", "AUTH=original");
        assert_eq!(body, hex(TOPIC));
        submitted.send(()).unwrap();
        held.recv_timeout(Duration::from_secs(4)).unwrap();
        reply(send.get_mut(), CREATED, "");
        respond(
            &listener,
            "list_messages",
            "AUTH=original",
            VERIFY,
            &hex(SOURCE),
        );
        respond(&listener, "create_message", "AUTH=original", REPLY, CREATED);
        let mut response = next_rpc(&listener, "catch_up_group", "AUTH=original");
        reply(
            response.get_mut(),
            &recovery::page(1, &[recovery_echo()]),
            "",
        );
    });
    let first = frame_request("forward-topic", Some(command(None, "native-forward")));
    let attempt = dispatch(&host, &first);
    let (result, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(
            scope.submit_command(&api, &mut cookies, signals.shutdown.clone(), attempt, now),
            async {
                seen.await.unwrap();
                let foreign = raw_echo("peer", "one", "created-thread", "native-forward");
                let wrong_space = raw_echo("self", "other", "created-thread", "native-forward");
                for (id, wire) in [("wrong-author", foreign), ("wrong-destination", wrong_space)] {
                    with_echo(wire, |arrays| {
                        assert_eq!(host.borrow_mut().google_channel_reads(&provider, id, arrays, now()).unwrap().len(), 1);
                    });
                }
                let echo = raw_echo("self", "one", "created-thread", "native-forward");
                let receipt = with_echo(echo, |arrays| {
                    assert!(host.borrow_mut().google_channel_reads(&provider, "echo", arrays, now()).unwrap().is_empty());
                    host.borrow_mut().commit_google_channel(&provider, "echo", arrays, now()).unwrap()
                });
                let page = EventPage::decode(&receipt.page).unwrap();
                let event: Value = serde_json::from_str(page.events.last().unwrap().event.get()).unwrap();
                let snapshot = &event["message"]["content"]["forwarded"];
                assert_eq!(snapshot["source"], json!({
                    "id":"source-message", "conversation":"space/other", "thread":"source-thread",
                    "sender":"peer", "text":"Verified provider content", "createdAt":"2026-09-21T14:13:20.123456Z", "isDeleted":false
                }));
                assert_eq!(snapshot["senderName"], "Verified Author");
                assert_eq!(snapshot["senderAvatarURL"], "https://images.example.test/portrait");
                assert_eq!(snapshot["attachments"], json!([{"id":"verified-spool","name":"source.png","contentType":"image/png"}]));
                assert!(event["message"]["content"]["quote"].is_null());
                let media = serde_json::to_vec(&json!({
                    "header":{"version":{"major":1,"minor":0},"requestID":"media","accountID":"cache","accountRevision":"initial:cache"},
                    "operation":"beginDownloadTransfer","payload":{
                        "operationID":"media", "selector":{"type":"attachment","id":"verified-spool"},"rendition":"preview","maximumBytes":100
                    }
                })).unwrap();
                assert!(matches!(host.borrow_mut().start_request(&media, TRUSTED, now()).unwrap(), RequestStart::Download { .. }));
                release.send(()).unwrap();
            },
        )
    }).await.unwrap();
    assert_success(&result.unwrap(), "forward-topic");
    let second = frame_request(
        "forward-reply",
        Some(command(Some("destination-thread"), "native-reply-forward")),
    );
    let result = time::timeout(
        Duration::from_secs(4),
        scope.submit_command(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            dispatch(&host, &second),
            now,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_success(&result, "forward-reply");
    for (thread, matches) in [("destination-thread", true), ("elsewhere", false)] {
        let wire = raw_echo("self", "one", thread, "native-reply-forward");
        let reads = with_echo(wire, |arrays| {
            host.borrow_mut()
                .google_channel_reads(&provider, "reply-echo", arrays, now())
                .unwrap()
        });
        assert_eq!(reads.is_empty(), matches);
    }
    let updates = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    time::timeout(
        Duration::from_secs(4),
        scope.recover(
            &transport,
            &mut cookies,
            signals.shutdown,
            GoogleRecoveryTarget::Group {
                conversation: "space/one",
                through: 17,
            },
            now(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let LiveEventPoll::Frame(recovered) = updates.try_next() else {
        panic!("expected a recovered forward");
    };
    let page = EventPage::decode(&recovered).unwrap();
    let event = page.events.last().unwrap();
    assert!(!event.is_live_arrival);
    let payload: Value = serde_json::from_str(event.event.get()).unwrap();
    assert_eq!(payload["message"]["id"], "recovered-forward");
    assert_eq!(
        payload["message"]["content"]["forwarded"]["source"]["text"],
        "Verified provider content"
    );
    server.join().unwrap();
    drop(host);
    let reopened = RefCell::new(directory.host());
    let provider = reopened.borrow_mut().open_provider("cache", now()).unwrap();
    let RequestStart::Reply(replayed) = reopened
        .borrow_mut()
        .start_request(&first, TRUSTED, now())
        .unwrap()
    else {
        panic!("durable forward dispatched again");
    };
    assert_success(&replayed, "forward-topic");
    let wire = raw_echo("self", "one", "created-thread", "native-forward");
    assert_eq!(
        with_echo(wire, |arrays| reopened
            .borrow_mut()
            .google_channel_reads(&provider, "new-generation", arrays, now())
            .unwrap()
            .len()),
        1
    );
}

#[tokio::test]
async fn refuses_unproved_forward_sources_and_rechecks_visibility_before_writing() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let mut absent = command(None, "absent");
    absent["content"]["forwardSource"]["conversation"] = json!("space/not-visible");
    let mut with_upload = command(None, "combined");
    with_upload["attachments"] = json!([{"id":"file","name":"f","contentType":"text/plain"}]);
    let mut display = command(None, "display");
    display["content"]["forwarded"] = json!({"source": {"text": "forged"}});
    let mut quoted = command(None, "both");
    quoted["content"]["quote"] = quoted["content"]["forwardSource"].clone();
    let mut deleted = command(None, "flagged");
    deleted["content"]["forwardSource"]["isDeleted"] = json!(true);
    for (id, payload, expected) in [
        ("absent", absent, "notAuthorized"),
        ("upload", with_upload, "notAuthorized"),
        ("display", display, "unsupportedOperation"),
        ("both", quoted, "invalidRequest"),
        ("flagged", deleted, "invalidRequest"),
    ] {
        let RequestStart::Reply(refusal) = host
            .borrow_mut()
            .start_request(&frame_request(id, Some(payload)), TRUSTED, now())
            .unwrap()
        else {
            panic!("unproved forward reached a provider");
        };
        refused(&refusal, expected);
    }
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = session(&host, &provider);
    let (_stop, signals) = signals();
    let (checking, underway) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let (settled, finish) = mpsc::channel();
    let server = thread::spawn(move || {
        for source in [WRONG, DELETED, SYSTEM] {
            respond(
                &listener,
                "list_messages",
                "AUTH=original",
                VERIFY,
                &hex(source),
            );
        }
        let (mut socket, body) = next_rpc_with_body(&listener, "list_messages", "AUTH=original");
        assert_eq!(body, hex(VERIFY));
        checking.send(()).unwrap();
        held.recv_timeout(Duration::from_secs(4)).unwrap();
        reply(socket.get_mut(), &hex(SOURCE), "");
        finish.recv_timeout(Duration::from_secs(4)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
    for id in ["wrong", "deleted", "system"] {
        let bytes = frame_request(id, Some(command(None, id)));
        let response = time::timeout(
            Duration::from_secs(4),
            scope.submit_command(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                dispatch(&host, &bytes),
                now,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        refused(&response, "messageNotSent");
    }
    let bytes = frame_request("revoked", Some(command(None, "revoked")));
    let (result, ()) = time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            scope.submit_command(
                &api,
                &mut cookies,
                signals.shutdown,
                dispatch(&host, &bytes),
                now,
            ),
            async {
                underway.await.unwrap();
                host.borrow_mut()
                    .commit_provider(
                        &provider,
                        &ProviderDelivery {
                            id: "removed",
                            events: &[
                                br#"{"type":"conversationRemoved","conversationID":"space/other"}"#,
                            ],
                            previous_checkpoint: None,
                            checkpoint: None,
                            is_live: false,
                        },
                        now(),
                    )
                    .unwrap();
                release.send(()).unwrap();
            }
        )
    })
    .await
    .unwrap();
    refused(&result.unwrap(), "messageNotSent");
    settled.send(()).unwrap();
    server.join().unwrap();
}

fn seed(host: &RefCell<ControlHost>) -> ProviderHandle {
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
        id:"directory",events:&[br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"},{"id":"space/other","kind":"space"}]}"#],
        previous_checkpoint:None,checkpoint:None,is_live:false,
    },now()).unwrap();
    provider
}

fn command(thread: Option<&str>, local: &str) -> Value {
    json!({
        "type":"sendMessage","conversationID":"space/one","threadID":thread,
        "text":"Forwarded with a note","localID":local,"attachments":[],"mentions":[],
        "content":{"forwardSource":{
            "conversation":"space/other","thread":"source-thread","id":"source-message",
            "sender":"fake-sender","createdAt":"1970-01-01T00:00:00Z","text":"Untrusted display fields"
        }}
    })
}

fn raw_echo(sender: &str, destination: &str, thread: &str, local: &str) -> Value {
    json!([{"8":[[{"12":6,"6":[[{
        "1":[[null,null,null,[null,thread,[[destination]]]],"forwarded-visible"],
        "2":[[sender]],"3":"1790000000234567","10":"Forwarded with a note","11":[[28]],"14":local
    }]]}]]}])
}

fn recovery_echo() -> Vec<u8> {
    use recovery::{number, part};
    let group = b"\x0a\x05\x0a\x03one";
    let mut topic = Vec::new();
    part(&mut topic, 2, b"destination-thread");
    part(&mut topic, 3, group);
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic);
    let mut address = Vec::new();
    part(&mut address, 1, &parent);
    part(&mut address, 2, b"recovered-forward");
    let mut message = Vec::new();
    part(&mut message, 1, &address);
    part(&mut message, 2, b"\x0a\x06\x0a\x04self");
    number(&mut message, 3, 1_790_000_000_234_567);
    part(&mut message, 10, b"Forwarded with a note");
    part(&mut message, 11, b"\x08\x1c");
    part(&mut message, 14, b"native-reply-forward");
    let mut posted = Vec::new();
    part(&mut posted, 1, &message);
    let mut body = Vec::new();
    part(&mut body, 6, &posted);
    number(&mut body, 12, 6);
    let mut event = Vec::new();
    part(&mut event, 1, group);
    part(&mut event, 4, &body);
    part(&mut event, 7, b"\x08\x11");
    event
}

fn with_echo<T>(event: Value, read: impl FnOnce(&[Array<'_>]) -> T) -> T {
    use crate::channel_host::{Action, Channel, ResponseMode, Step};
    let ticket = |step: Step, expected: ResponseMode| {
        let Some(Action::Send {
            ticket, response, ..
        }) = step.action
        else {
            panic!("missing channel action");
        };
        assert_eq!(response, expected);
        ticket
    };
    let mut channel = Channel::new(12);
    let registration = ticket(channel.connect(), ResponseMode::Registration);
    let stream = ticket(
        channel.registered(registration, "fixture"),
        ResponseMode::OpenStream,
    );
    let ping = ticket(
        channel.opened(stream, 200, Some(br#"[[0,["c","fixture"]]]"#)),
        ResponseMode::InitialPing,
    );
    assert!(matches!(
        channel.ping_accepted(ping).action,
        Some(Action::Read { .. })
    ));
    let mut read = Some(read);
    let mut result = None;
    let bytes = super::super::frame(&json!([[17, [[event]]]]));
    channel.receive(stream, &bytes, |array| {
        result = Some(read.take().unwrap()(array));
        true
    });
    result.unwrap()
}

fn assert_success(reply: &[u8], id: &str) {
    assert_eq!(
        Response::decode(reply).unwrap().result,
        ReplyResult::Success(json!({"id":id,"state":"succeeded","result":{}}))
    );
}

fn refused(reply: &[u8], code: &str) {
    assert_eq!(
        Response::decode(reply).unwrap().result,
        ReplyResult::Failure {
            code: code.into(),
            details: None
        }
    );
}
