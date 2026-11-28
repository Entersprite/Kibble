use super::*;
use crate::service_wire::host::{GoogleAttachmentDownload, GoogleDownloadError, ProviderHandle};

mod service;

pub(super) const TOKEN: &str = "opaque+/ %?";
const ENCODED: &str = "content_type=image%2Fpng&attachment_token=opaque%2B%2F%20%25%3F";

#[tokio::test]
async fn requests_swift_renditions_and_keeps_credentials_at_the_authorized_origin() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let redirect = outside.local_addr().unwrap();
    let server = thread::spawn(move || {
        let mut original = expect(&listener, "FIFE_URL", "&sz=w1024", "original");
        write!(original.get_mut(), "HTTP/1.1 302 Found\r\nLocation: http://{redirect}/preview\r\nSet-Cookie: AUTH=rotated; Path=/u/2/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        let (mut anonymous, request) = accept(&outside);
        assert_eq!(request.target, "/preview");
        assert_eq!(request.optional_header("cookie"), None);
        assert_eq!(request.optional_header("x-framework-xsrf-token"), None);
        assert_eq!(request.optional_header("referer"), None);
        reply(
            anonymous.get_mut(),
            b"preview",
            "Content-Type: image/png\r\nSet-Cookie: AUTH=foreign\r\n",
        );
        let mut original = expect(&listener, "FIFE_URL", "&sz=w10000-h10000", "rotated");
        reply(
            original.get_mut(),
            b"original",
            "Content-Type: image/png\r\n",
        );
        let mut file = expect(&listener, "DOWNLOAD_URL", "", "rotated");
        reply(
            file.get_mut(),
            b"file",
            "Content-Type: image/png\r\nContent-Disposition: attachment; filename=photo.png\r\n",
        );
    });
    let (_stop, signals) = signals();
    for (rendition, name) in [
        (AttachmentRendition::Preview, "preview"),
        (AttachmentRendition::Original, "original"),
        (AttachmentRendition::File, "file"),
    ] {
        let spool = directory.0.join(name);
        let mut progress = Vec::new();
        let result = time::timeout(
            Duration::from_secs(4),
            scope.download_attachment(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                request(rendition, &spool, 80),
                |count, expected| progress.push((count, expected)),
                now,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fs::read(spool).unwrap(), name.as_bytes());
        assert_eq!(result.byte_size, name.len() as u64);
        assert_eq!(result.content_type.as_deref(), Some("image/png"));
        assert_eq!(
            result.content_disposition.as_deref(),
            (name == "file").then_some("attachment; filename=photo.png")
        );
        assert_eq!(
            progress.last(),
            Some(&(result.byte_size, Some(result.byte_size)))
        );
    }
    assert_eq!(cookies.auth, "AUTH=rotated");
    server.join().unwrap();
}

#[tokio::test]
async fn checks_source_visibility_before_network_and_again_after_streaming() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (_stop, signals) = signals();
    let spool = directory.0.join("revoked");
    let missing = GoogleAttachmentDownload {
        id: "absent",
        ..request(AttachmentRendition::File, &spool, 80)
    };
    assert_eq!(
        time::timeout(
            Duration::from_secs(2),
            scope.download_attachment(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                missing,
                |_, _| {},
                now,
            )
        )
        .await
        .unwrap(),
        Err(GoogleDownloadError::NotAuthorized)
    );
    let (resume, permitted) = mpsc::channel();
    let (progressed, first_bytes) = oneshot::channel();
    let server = thread::spawn(move || {
        let mut file = expect(&listener, "DOWNLOAD_URL", "", "original");
        file.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhalf").unwrap();
        permitted.recv_timeout(Duration::from_secs(5)).unwrap();
        file.get_mut().write_all(b"done").unwrap();
    });
    let mut progressed = Some(progressed);
    let download = scope.download_attachment(
        &api,
        &mut cookies,
        signals.shutdown,
        request(AttachmentRendition::File, &spool, 80),
        |count, _| {
            if let Some(signal) = progressed.take() {
                signal.send(count).unwrap();
            }
        },
        now,
    );
    let (result, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(download, async {
            assert_eq!(first_bytes.await.unwrap(), 4);
            assert!(spool.is_file());
            ingest(
                &host,
                &provider,
                "delete",
                &[br#"{"type":"messageDeleted","id":"message","conversationID":"space/one"}"#],
            );
            resume.send(()).unwrap();
        })
    })
    .await
    .unwrap();
    assert_eq!(result, Err(GoogleDownloadError::NotAuthorized));
    assert!(!spool.exists());
    server.join().unwrap();
}

#[tokio::test]
async fn cancelling_mid_download_discards_the_partial_file() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (stop, signals) = signals();
    let (finished, hold) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut file = expect(&listener, "DOWNLOAD_URL", "", "original");
        file.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhalf")
            .unwrap();
        hold.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let spool = directory.0.join("cancelled");
    let result = time::timeout(
        Duration::from_secs(4),
        session(&host, &provider).download_attachment(
            &api,
            &mut cookies,
            signals.shutdown,
            request(AttachmentRendition::File, &spool, 80),
            |count, _| {
                assert_eq!(count, 4);
                assert!(spool.is_file());
                stop.send(true).unwrap();
            },
            now,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        Err(GoogleDownloadError::Transfer(DownloadError::Cancelled))
    );
    assert!(!spool.exists());
    finished.send(()).unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn bounds_unknown_length_rejects_signin_and_removes_failed_spool_files() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let scope = session(&host, &provider);
    let (listener, transport) = fixture();
    let api = transport.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut oversized = expect(&listener, "DOWNLOAD_URL", "", "original");
        reply(oversized.get_mut(), b"oversized", "");
        let mut chunked = expect(&listener, "DOWNLOAD_URL", "", "original");
        chunked.get_mut().write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nok\r\n6\r\nexcess\r\n0\r\n\r\n").unwrap();
        let mut truncated = expect(&listener, "DOWNLOAD_URL", "", "original");
        truncated
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n")
            .unwrap();
        drop(truncated);
        let mut login = expect(&listener, "DOWNLOAD_URL", "", "original");
        login.get_mut().write_all(b"HTTP/1.1 302 Found\r\nLocation: https://accounts.google.com/ServiceLogin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        let mut html = expect(&listener, "DOWNLOAD_URL", "", "original");
        reply(
            html.get_mut(),
            b"html",
            "Content-Type: text/html; charset=utf-8\r\n",
        );
        let mut occupied = expect(&listener, "DOWNLOAD_URL", "", "original");
        reply(occupied.get_mut(), b"test", "");
    });
    let (_stop, signals) = signals();
    for (i, error) in [
        DownloadError::TooLarge,
        DownloadError::TooLarge,
        DownloadError::Truncated {
            expected: 3,
            received: 0,
        },
        DownloadError::SignInRequired,
        DownloadError::HtmlInsteadOfAttachment,
        DownloadError::Destination,
    ]
    .into_iter()
    .enumerate()
    {
        let spool = directory.0.join(format!("failure-{i}"));
        if error == DownloadError::Destination {
            fs::write(&spool, b"previous").unwrap();
        }
        let result = time::timeout(
            Duration::from_secs(4),
            scope.download_attachment(
                &api,
                &mut cookies,
                signals.shutdown.clone(),
                request(AttachmentRendition::File, &spool, 4),
                |_, _| {},
                now,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, Err(GoogleDownloadError::Transfer(error)));
        if error == DownloadError::Destination {
            assert_eq!(fs::read(spool).unwrap(), b"previous");
        } else {
            assert!(!spool.exists());
        }
    }
    server.join().unwrap();
}

fn request(
    rendition: AttachmentRendition,
    destination: &Path,
    maximum_bytes: u64,
) -> GoogleAttachmentDownload<'_> {
    GoogleAttachmentDownload {
        id: TOKEN,
        rendition,
        destination,
        maximum_bytes,
    }
}

fn seed(host: &RefCell<ControlHost>) -> ProviderHandle {
    seed_at(host, now())
}

pub(super) fn seed_at(host: &RefCell<ControlHost>, received: DateTime<Utc>) -> ProviderHandle {
    let provider = host.borrow_mut().open_provider("cache", received).unwrap();
    let attachment = serde_json::to_vec(&json!({"type":"messageReceived","message":{
        "id":"message", "conversationID":"space/one", "threadID":"thread", "sender":"peer",
        "createdAt":"2026-09-20T17:34:44Z", "text":"with attachment",
        "attachments":[{"id":TOKEN,"name":"photo.png","contentType":"image/png"}]
    }}))
    .unwrap();
    host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
        id: "directory", events: &[
            br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"}]}"#,
            &attachment,
        ], previous_checkpoint: None, checkpoint: None, is_live: false,
    }, received).unwrap();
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

fn ingest(host: &RefCell<ControlHost>, provider: &ProviderHandle, id: &str, events: &[&[u8]]) {
    host.borrow_mut()
        .commit_provider(
            provider,
            &ProviderDelivery {
                id,
                events,
                previous_checkpoint: None,
                checkpoint: None,
                is_live: false,
            },
            now(),
        )
        .unwrap();
}

pub(super) fn expect(
    listener: &TcpListener,
    kind: &str,
    size: &str,
    auth: &str,
) -> BufReader<TcpStream> {
    let (socket, request) = accept(listener);
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        format!("/u/2/api/get_attachment_url?url_type={kind}&{ENCODED}{size}")
    );
    assert_eq!(
        request.header("cookie"),
        format!("COMPASS=old; AUTH={auth}; COMPASS=new")
    );
    assert_eq!(request.header("x-framework-xsrf-token"), "test");
    socket
}
