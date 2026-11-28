use super::{
    recovery::{number, part},
    writes::{dispatch, frame_request, hex},
    *,
};
use crate::service_wire::{
    ReplyResult, Response,
    host::{GoogleAttachmentError, GoogleStagedUpload, ProviderHandle, RequestStart},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::{Arc, Mutex};

mod service;

const MEMBERSHIP: &str = "12130a080a060a0473656c661a070a050a036f6e65a206091003188acdff8e8347";
pub(super) const JOINED: &str = "12170a130a080a060a0473656c661a070a050a036f6e651802";
pub(super) const METADATA: &str = "0a0d6e61746976652d75706c6f61641a0c70726f76696465722e64617422126170706c69636174696f6e2f782d746573742a0608c00210b401b8092a";
const SEND_ATTACHMENT: &str = "12001a43080d523c0a0d6e61746976652d75706c6f61641a0c70726f76696465722e64617422126170706c69636174696f6e2f782d746573742a0608c00210b401b8092aa00101220875706c6f616465642a070a050a036f6e6540014a020801a206091003188acdff8e8347";
const WORLD: &str = "0a091003188acdff8e8347120308e7072801";

#[tokio::test]
async fn verified_spool_upload_survives_reopen_and_uses_original_provider_metadata_when_sent() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let scope = session(&host, &provider);
    let (_stop, signals) = signals();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let bytes: Vec<_> = (0..150_000).map(|index| (index % 239) as u8).collect();
    let length = bytes.len();
    let staged = stage(&directory, "space/one", &bytes);
    let server = thread::spawn(move || {
        join_space(&listener, &hex(JOINED));
        let mut start = start(&listener, "one", length);
        let extra = format!(
            "X-Goog-Upload-URL: http://{address}/u/2/upload/id?opaque=query\r\nSet-Cookie: AUTH=upload; Path=/u/2/\r\n"
        );
        reply(start.get_mut(), &[], &extra);

        let (mut finish, request) = accept(&listener);
        assert_eq!(request.method, "PUT");
        assert_eq!(request.target, "/u/2/upload/id?opaque=query");
        assert_eq!(request.header("x-goog-upload-protocol"), "resumable");
        assert_eq!(request.header("x-goog-upload-command"), "upload, finalize");
        assert_eq!(request.header("x-goog-upload-offset"), "0");
        assert_eq!(request.header("x-framework-xsrf-token"), "test");
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=upload; COMPASS=new"
        );
        assert_eq!(request.header("content-length"), "150000");
        let mut uploaded = vec![0; length];
        finish.read_exact(&mut uploaded).unwrap();
        assert_eq!(uploaded, bytes);
        reply(
            finish.get_mut(),
            STANDARD.encode(hex(METADATA)).as_bytes(),
            "Set-Cookie: AUTH=finished; Path=/u/2/\r\n",
        );

        let (mut message, payload) = next_rpc_with_body(&listener, "create_topic", "AUTH=finished");
        assert_eq!(payload, hex(SEND_ATTACHMENT));
        reply(message.get_mut(), b"\x0a\x05\x0a\x03\x12\x01x", "");
    });
    let tracker = Arc::clone(&progress);
    let attachment = time::timeout(
        Duration::from_secs(5),
        scope.upload_attachment(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            staged,
            move |offset| tracker.lock().unwrap().push(offset),
            now,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        attachment,
        json!({"id":"native-upload","name":"provider.dat","contentType":"application/x-test","byteSize":150_000,"width":320,"height":180})
    );
    {
        let tracked = progress.lock().unwrap();
        assert!(tracked.len() > 1);
        assert!(tracked.windows(2).all(|bytes| bytes[0] < bytes[1]));
        assert_eq!(tracked.last(), Some(&150_000));
    }
    let cross = frame_request("wrong-space", Some(send("space/other", attachment.clone())));
    let RequestStart::Reply(refused) = host
        .borrow_mut()
        .start_request(&cross, TRUSTED, now())
        .unwrap()
    else {
        panic!("cross-space upload authorized");
    };
    assert_eq!(
        Response::decode(&refused).unwrap().result,
        ReplyResult::Failure {
            code: "notAuthorized".into(),
            details: None
        }
    );
    drop(host);
    let reopened = RefCell::new(directory.host());
    let provider = reopened.borrow_mut().open_provider("cache", now()).unwrap();
    let scope = session(&reopened, &provider);
    let command = frame_request("with-upload", Some(send("space/one", attachment)));
    let result = time::timeout(
        Duration::from_secs(5),
        scope.submit_command(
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
    assert_eq!(
        Response::decode(&result).unwrap().result,
        ReplyResult::Success(json!({"id":"with-upload","state":"succeeded","result":{}}))
    );
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn unproved_membership_and_an_untrusted_upload_target_never_receive_file_bytes() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let outside_address = outside.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (finish, done) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut mismatched = hex(JOINED);
        mismatched[12] = b'x';
        join_space(&listener, &mismatched);
        join_space(&listener, &hex(JOINED));
        let mut start = start(&listener, "one", 3);
        reply(
            start.get_mut(),
            &[],
            &format!("X-Goog-Upload-URL: http://{outside_address}/u/2/upload/invalid\r\n"),
        );
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        for socket in [listener, outside] {
            socket.set_nonblocking(true).unwrap();
            assert!(
                matches!(socket.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        }
    });
    let mut bad_length = stage(&directory, "space/one", b"abc");
    bad_length.byte_size = 4;
    let wrong_size = scope
        .upload_attachment(
            &api,
            &mut cookies,
            signals.shutdown.clone(),
            bad_length,
            |_| panic!("invalid file uploaded"),
            now,
        )
        .await;
    assert_eq!(
        wrong_size,
        Err(GoogleAttachmentError::Upload(
            crate::channel_http::UploadError::InvalidFile
        ))
    );
    for expected in [
        GoogleAttachmentError::NotAuthorized,
        GoogleAttachmentError::Upload(crate::channel_http::UploadError::RejectedAddress),
    ] {
        let staged = stage(&directory, "space/one", b"abc");
        let result = time::timeout(
            Duration::from_secs(5),
            scope.upload_attachment(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                staged,
                |_| panic!("refused file uploaded"),
                now,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, Err(expected));
    }
    finish.send(()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn direct_message_upload_checks_the_world_and_recognizes_a_zero_byte_file() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        let (mut world, request) =
            next_rpc_with_body(&listener, "paginated_world", "AUTH=original");
        assert_eq!(request, hex(WORLD));
        reply(world.get_mut(), &direct_world(), "");
        let mut start = start(&listener, "pair", 0);
        reply(
            start.get_mut(),
            &[],
            &format!("X-Goog-Upload-URL: http://{address}/u/2/upload/zero\r\n"),
        );
        let (mut finish, request) = accept(&listener);
        assert_eq!(request.header("content-length"), "0");
        reply(finish.get_mut(), b"\x0a\x04zero", "");
    });
    let staged = stage(&directory, "dm/pair", b"");
    let result = time::timeout(
        Duration::from_secs(4),
        scope.upload_attachment(
            &api,
            &mut cookies,
            signals.shutdown,
            staged,
            |_| panic!("zero file reported bytes"),
            now,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        result,
        json!({"id":"zero","name":"cafe\u{301}\n.dat","contentType":"application/octet-stream","byteSize":0,"width":4})
    );
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn retiring_the_provider_during_upload_start_prevents_the_file_request() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let address = listener.local_addr().unwrap();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(address);
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let (requested, waiting) = oneshot::channel();
    let (release, authorized) = mpsc::channel();
    let (finish, inspect) = mpsc::channel();
    let server = thread::spawn(move || {
        join_space(&listener, &hex(JOINED));
        let mut start = start(&listener, "one", 3);
        requested.send(()).unwrap();
        authorized.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            start.get_mut(),
            &[],
            &format!("X-Goog-Upload-URL: http://{address}/u/2/upload/stale\r\n"),
        );
        inspect.recv_timeout(Duration::from_secs(5)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let staged = stage(&directory, "space/one", b"abc");
    let (result, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(
            scope.upload_attachment(
                &api,
                &mut cookies,
                signals.shutdown,
                staged,
                |_| panic!("stale file uploaded"),
                now
            ),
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
        result,
        Err(GoogleAttachmentError::Session(GoogleLiveError::Ingress(
            ProviderIngressError::Inactive
        )))
    );
    finish.send(()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn stage<'a>(directory: &Directory, conversation: &'a str, bytes: &[u8]) -> GoogleStagedUpload<'a> {
    let path = directory.0.join("spool");
    fs::write(&path, bytes).unwrap();
    GoogleStagedUpload {
        conversation,
        file: fs::File::open(path).unwrap(),
        byte_size: bytes.len() as u64,
        name: "cafe\u{301}\n.dat",
        content_type: "application/octet-stream",
        width: Some(4),
        height: None,
    }
}

fn seed(host: &RefCell<ControlHost>) -> ProviderHandle {
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
        id: "directory", events: &[br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"},{"id":"space/other","kind":"space"},{"id":"dm/pair","kind":"directMessage"}]}"#],
        previous_checkpoint: None, checkpoint: None, is_live: false,
    }, now()).unwrap();
    provider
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

fn send(conversation: &str, attachment: Value) -> Value {
    json!({"type":"sendMessage","conversationID":conversation,"text":"","localID":"uploaded","attachments":[attachment]})
}

fn join_space(listener: &TcpListener, response: &[u8]) {
    respond_membership(listener, response, "AUTH=original");
}

pub(super) fn respond_membership(listener: &TcpListener, response: &[u8], auth: &str) {
    let (mut socket, request) = next_rpc_with_body(listener, "get_membership", auth);
    assert_eq!(request, hex(MEMBERSHIP));
    reply(socket.get_mut(), response, "");
}

fn start(listener: &TcpListener, group: &str, declared: usize) -> BufReader<TcpStream> {
    upload_start(listener, group, declared, "AUTH=original")
}

pub(super) fn upload_start(
    listener: &TcpListener,
    group: &str,
    declared: usize,
    auth: &str,
) -> BufReader<TcpStream> {
    let (socket, request) = accept(listener);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, format!("/u/2/uploads?group_id={group}"));
    assert_eq!(request.header("x-goog-upload-protocol"), "resumable");
    assert_eq!(request.header("x-goog-upload-command"), "start");
    assert_eq!(
        request
            .header("x-goog-upload-content-length")
            .parse::<usize>()
            .unwrap(),
        declared
    );
    assert_eq!(
        request.header("x-goog-upload-content-type"),
        "application/octet-stream"
    );
    assert_eq!(request.header("x-goog-upload-file-name"), "café .dat");
    assert_eq!(request.header("x-framework-xsrf-token"), "test");
    assert_eq!(
        request.header("cookie"),
        format!("COMPASS=old; {auth}; COMPASS=new")
    );
    assert!(
        request
            .optional_header("content-length")
            .is_none_or(|len| len == "0")
    );
    socket
}

fn direct_world() -> Vec<u8> {
    let mut dm = Vec::new();
    part(&mut dm, 1, b"pair");
    let mut group = Vec::new();
    part(&mut group, 3, &dm);
    let mut members = Vec::new();
    part(&mut members, 1, b"\x0a\x04self");
    part(&mut members, 1, b"\x0a\x04peer");
    let mut item = Vec::new();
    part(&mut item, 1, &group);
    part(&mut item, 6, &members);
    number(&mut item, 19, 1);
    let mut world = Vec::new();
    part(&mut world, 4, &item);
    world
}
