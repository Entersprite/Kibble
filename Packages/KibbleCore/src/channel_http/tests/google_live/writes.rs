use super::*;
use crate::service_wire::{
    ReplyResult, Response,
    host::{CommandDispatch, ProviderHandle, RequestStart},
};
use base64::{Engine, engine::general_purpose::STANDARD};

mod forwards;

pub(super) const CREATE_TOPIC: &str = "120a48656c6c6f20f09fa68a220a746573742d6c6f63616c2a070a050a036f6e6540014a020801a206091003188acdff8e8347";
const CREATE_REPLY: &str = "0a14221212067468726561641a081a060a047061697212055265706c79220a746573742d7265706c793a020801a206091003188acdff8e8347";
const ADDRESSED: &str =
    "0a1e0a13221112067468726561641a070a050a036f6e6512076d657373616765a206091003188acdff8e8347";
const EDIT: &str = "0a1e0a13221112067468726561641a070a050a036f6e6512076d65737361676512094564697420f09fa68a2a3608011a320a250a1b2219120d736f757263652d7468726561641a081a060a04706169721206736f7572636510c0849fd1edff96032002a2060e1003188acdff8e83472a03a80302";
const ADD: &str = "0a1e0a13221112067468726561641a070a050a036f6e6512076d65737361676512060a04f09fa68a1801a206091003188acdff8e8347";
const REMOVE: &str = "0a1f0a14221212067468726561641a081a060a047061697212076d657373616765120a12080a06637573746f6d1802a206091003188acdff8e8347";
const REFERENCE: &str = "0a5f0a1e0a13221112067468726561641a070a050a036f6e6512076d65737361676512080a060a0473656c66aa02320a250a1b2219120d736f757263652d7468726561641a081a060a04706169721206736f7572636510c0849fd1edff96037802";
const LOOKUP: &str = "0a080a060a0470656572a206091003188acdff8e8347";
const PROFILE: &str = "0a1d0a1b0a060a0470656572221170656572406578616d706c652e74657374";
const RICH_SEND: &str = "1212f09fa68a204050656572203a737061726b3a1a25080d521e0a0675706c6f61641a086e6f74652e747874220a746578742f706c61696ea001011a2f0806100318052a270a060a047065657210061a1b0a060a0470656572121170656572406578616d706c652e746573741a0a080810001802420208011a1f081910091807a00101d201130a110a08737061726b2d69641a05737061726b2204726963682a070a050a036f6e6540014a2d08011a290a1e0a13221112067468726561641a070a050a036f6e6512076d65737361676510c0849fd1edff9603a206091003188acdff8e8347";
const CREATED: &[u8] = b"\x0a\x05\x0a\x03\x12\x01x";
const ACKNOWLEDGED: &[u8] = b"\x1a\x02\x08\x01";
const REACTION_ACKNOWLEDGED: &[u8] = b"\x0a\x02\x08\x01";

#[tokio::test]
async fn authorized_message_writes_match_swift_and_complete_durable_receipts() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    let attachment = json!({"id":"upload","name":"note.txt","contentType":"text/plain"});
    let mut db = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
    let at = now().timestamp() as f64;
    db.write(|storage| {
        storage.remember_upload(
            b"upload",
            b"space/one",
            &serde_json::to_vec(&attachment).unwrap(),
            at,
            at + 90.0,
        )
    })
    .unwrap();
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = session(&host, &provider);
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        respond(
            &listener,
            "create_topic",
            "AUTH=original",
            CREATE_TOPIC,
            CREATED,
        );
        respond(
            &listener,
            "create_message",
            "AUTH=original",
            CREATE_REPLY,
            STANDARD.encode(CREATED).as_bytes(),
        );
        let mut get = rpc(&listener, "get_message", "AUTH=original", ADDRESSED);
        reply(
            get.get_mut(),
            &hex(REFERENCE),
            "Set-Cookie: AUTH=after-read; Path=/u/2/api/\r\n",
        );
        respond(
            &listener,
            "edit_message",
            "AUTH=after-read",
            EDIT,
            ACKNOWLEDGED,
        );
        respond(
            &listener,
            "delete_message",
            "AUTH=after-read",
            ADDRESSED,
            ACKNOWLEDGED,
        );
        respond(
            &listener,
            "update_reaction",
            "AUTH=after-read",
            ADD,
            REACTION_ACKNOWLEDGED,
        );
        respond(
            &listener,
            "update_reaction",
            "AUTH=after-read",
            REMOVE,
            REACTION_ACKNOWLEDGED,
        );
        respond(
            &listener,
            "get_members",
            "AUTH=after-read",
            LOOKUP,
            &hex(PROFILE),
        );
        respond(
            &listener,
            "create_topic",
            "AUTH=after-read",
            RICH_SEND,
            CREATED,
        );
    });
    let commands = [
        ("post", simple_send()),
        (
            "reply",
            json!({"type":"sendMessage","conversationID":"dm/pair","threadID":"thread","text":"Reply","localID":"test-reply"}),
        ),
        ("edit", edit()),
        (
            "delete",
            json!({"type":"deleteMessage","conversationID":"space/one","threadID":"thread","id":"message"}),
        ),
        (
            "add",
            json!({"type":"setReaction","conversationID":"space/one","threadID":"thread","messageID":"message","emoji":"🦊","add":true}),
        ),
        (
            "remove",
            json!({"type":"setReaction","conversationID":"dm/pair","threadID":"thread","messageID":"message","emoji":"", "add":false,"customEmoji":{"id":"custom","shortcode":"spark"}}),
        ),
        (
            "rich",
            json!({"type":"sendMessage","conversationID":"space/one","text":"🦊 @Peer :spark:","localID":"rich","attachments":[attachment],"mentions":[{"target":{"type":"user","id":"peer"},"start":3,"length":5,"mode":"withoutAdding"}],"content":{"formatting":[{"style":"bold","start":0,"length":2}],"customEmoji":[{"start":9,"length":7,"emoji":{"id":"spark-id","shortcode":"spark"}}],"quote":{"id":"message","conversation":"space/one","thread":"thread","createdAt":"2026-09-21T14:13:20.123456Z"}}}),
        ),
    ];
    time::timeout(Duration::from_secs(7), async {
        for (id, command) in commands {
            let request = frame_request(id, Some(command));
            let reply = scope
                .submit_command(
                    &api,
                    &mut cookies,
                    signals.shutdown.clone(),
                    dispatch(&host, &request),
                    now,
                )
                .await
                .unwrap();
            assert_eq!(
                Response::decode(&reply).unwrap().result,
                ReplyResult::Success(json!({"id":id,"state":"succeeded","result":{}}))
            );
            let RequestStart::Reply(replayed) = host
                .borrow_mut()
                .start_request(&request, TRUSTED, now())
                .unwrap()
            else {
                panic!("duplicate effect");
            };
            assert_eq!(reply, replayed);
        }
    })
    .await
    .unwrap();
    assert_eq!(sequence(&host), 0);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn before_and_after_transmission_failures_keep_distinct_durable_outcomes() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let (stop, cancelled) = signals();
    let (_stop, running) = signals();
    stop.send(true).unwrap();
    let mut invalid = simple_send();
    invalid["content"] = json!({"formatting":[{"style":"bold","start":7,"length":1}]});
    let server = thread::spawn(move || {
        respond(
            &listener,
            "create_topic",
            "AUTH=original",
            CREATE_TOPIC,
            &[],
        );
        let _connection = rpc(&listener, "create_topic", "AUTH=original", CREATE_TOPIC);
    });
    for (id, command, shutdown, code, state) in [
        (
            "invalid",
            invalid,
            running.shutdown.clone(),
            "messageNotSent",
            "failed",
        ),
        (
            "cancelled",
            simple_send(),
            cancelled.shutdown,
            "messageNotSent",
            "failed",
        ),
        (
            "missing-proof",
            simple_send(),
            running.shutdown.clone(),
            "operationUnknown",
            "unknown",
        ),
        (
            "lost-reply",
            simple_send(),
            running.shutdown.clone(),
            "operationUnknown",
            "unknown",
        ),
    ] {
        let request = frame_request(id, Some(command));
        let reply = time::timeout(
            Duration::from_secs(5),
            scope.submit_command(&api, &mut cookies, shutdown, dispatch(&host, &request), now),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            Response::decode(&reply).unwrap().result,
            ReplyResult::Failure {
                code: code.into(),
                details: None
            }
        );
        assert_eq!(stored_state(&host, id), state);
        assert!(matches!(
            host.borrow_mut()
                .start_request(&request, TRUSTED, now())
                .unwrap(),
            RequestStart::Reply(_)
        ));
    }
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn late_edit_read_cannot_send_after_the_provider_retires() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let (_stop, signals) = signals();
    let (requested, waiting) = oneshot::channel();
    let (release, allowed) = mpsc::channel();
    let (finish, inspect) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = rpc(&listener, "get_message", "AUTH=original", ADDRESSED);
        requested.send(()).unwrap();
        allowed.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(socket.get_mut(), &hex(REFERENCE), "");
        inspect.recv_timeout(Duration::from_secs(5)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let request = frame_request("stale-edit", Some(edit()));
    let command = dispatch(&host, &request);
    let (reply, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(
            scope.submit_command(&api, &mut cookies, signals.shutdown, command, now),
            async {
                waiting.await.unwrap();
                let mut host = host.borrow_mut();
                host.close_provider(&provider);
                host.open_provider("cache", now()).unwrap();
                release.send(()).unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(
        Response::decode(&reply.unwrap()).unwrap().result,
        ReplyResult::Failure {
            code: "operationUnknown".into(),
            details: None
        }
    );
    assert_eq!(stored_state(&host, "stale-edit"), "unknown");
    finish.send(()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn session<'a>(
    host: &'a RefCell<ControlHost>,
    provider: &'a ProviderHandle,
) -> GoogleLiveSession<'a> {
    GoogleLiveSession {
        host,
        provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    }
}

pub(super) fn simple_send() -> Value {
    json!({"type":"sendMessage","conversationID":"space/one","text":"Hello 🦊","localID":"test-local"})
}

fn edit() -> Value {
    json!({"type":"editMessage","conversationID":"space/one","threadID":"thread","id":"message","text":"Edit 🦊"})
}

pub(super) fn frame_request(id: &str, command: Option<Value>) -> Vec<u8> {
    let mut payload = json!({"operationID":id});
    let mut operation = "getOperation";
    if let Some(command) = command {
        operation = "sendCommand";
        payload["command"] = command;
    }
    serde_json::to_vec(&json!({"header":{"version":{"major":1,"minor":7},"requestID":id,"accountID":"cache","accountRevision":"initial:cache"},"operation":operation,"payload":payload})).unwrap()
}

pub(super) fn dispatch(host: &RefCell<ControlHost>, request: &[u8]) -> CommandDispatch {
    match host
        .borrow_mut()
        .start_request(request, TRUSTED, now())
        .unwrap()
    {
        RequestStart::Dispatch(dispatch) => dispatch,
        #[cfg(feature = "service-runtime")]
        RequestStart::LoadMembers(_)
        | RequestStart::LoadHistory(_)
        | RequestStart::LoadDirectory(_)
        | RequestStart::SetThreadFollowed(_)
        | RequestStart::MessageLabels(_)
        | RequestStart::LoadStars(_)
        | RequestStart::SearchMessages(_)
        | RequestStart::ReadPeople(_)
        | RequestStart::Management(_)
        | RequestStart::WriteConversation(_)
        | RequestStart::SyncedDrafts(_)
        | RequestStart::Scheduled(_)
        | RequestStart::Blocked(_)
        | RequestStart::SetAccountEnabled(_)
        | RequestStart::RunAccountLink(_)
        | RequestStart::RunAccountCleanup(_)
        | RequestStart::WaitQuery(_)
        | RequestStart::WaitCallState(_)
        | RequestStart::WaitCallCommand(_)
        | RequestStart::MeetingJoin(_)
        | RequestStart::MeetingLink(_)
        | RequestStart::WaitTypingPolicy(_) => {
            panic!("unexpected ancillary request")
        }
        RequestStart::Download { .. }
        | RequestStart::CancelTransfer(_)
        | RequestStart::BeginUpload(_)
        | RequestStart::FinalizeUpload(_)
        | RequestStart::WaitUpload(_) => {
            panic!("unexpected download dispatch")
        }
        RequestStart::Reply(reply) => panic!(
            "expected dispatch: {:?}",
            Response::decode(&reply).unwrap().result
        ),
    }
}

fn stored_state(host: &RefCell<ControlHost>, id: &str) -> String {
    let reply = host
        .borrow_mut()
        .handle(&frame_request(id, None), TRUSTED, now())
        .unwrap();
    let ReplyResult::Success(value) = Response::decode(&reply).unwrap().result else {
        panic!("missing stored receipt");
    };
    value["state"].as_str().unwrap().into()
}

fn rpc(listener: &TcpListener, method: &str, auth: &str, expected: &str) -> BufReader<TcpStream> {
    let (socket, body) = next_rpc_with_body(listener, method, auth);
    assert_eq!(body, hex(expected), "{method}");
    socket
}

fn respond(listener: &TcpListener, method: &str, auth: &str, request: &str, response: &[u8]) {
    let mut socket = rpc(listener, method, auth, request);
    reply(socket.get_mut(), response, "");
}

pub(super) fn hex(value: &str) -> Vec<u8> {
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}
