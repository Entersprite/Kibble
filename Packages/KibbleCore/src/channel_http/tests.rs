use super::*;
use crate::channel::Failure;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{
    format,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread, vec,
};
use tokio::sync::oneshot;

#[cfg(feature = "service-host")]
mod google_live;

// The synthetic wire frame 23\n[[17,["message","🦊"]]], encoded as gzip.
const FRAME: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0x33, 0x32, 0xe6, 0x8a, 0x8e, 0x36,
    0x34, 0xd7, 0x89, 0x56, 0xca, 0x4d, 0x2d, 0x2e, 0x4e, 0x4c, 0x4f, 0x55, 0xd2, 0x51, 0xfa, 0x30,
    0x7f, 0x59, 0x97, 0x52, 0x6c, 0x6c, 0x2c, 0x00, 0x2a, 0xcf, 0xfa, 0x7e, 0x1c, 0x00, 0x00, 0x00,
];

struct Cookies {
    endpoint: SocketAddr,
    auth: String,
    rotated: Vec<usize>,
    prefix: &'static str,
}

impl Cookies {
    fn new(endpoint: SocketAddr) -> Self {
        Self {
            endpoint,
            auth: "AUTH=original".into(),
            rotated: Vec::new(),
            prefix: "/u/2/webchannel/",
        }
    }

    fn check_url(&self, url: &Url) {
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.port(), Some(self.endpoint.port()));
        assert!(url.path().starts_with(self.prefix));
        assert_eq!(url.query(), None);
    }
}

impl CookieStore for Cookies {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable> {
        self.check_url(url);
        Ok(Some(format!("COMPASS=old; {}; COMPASS=new", self.auth)))
    }

    fn absorb(&mut self, url: &Url, cookies: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        self.check_url(url);
        self.rotated.push(cookies.len());
        for cookie in cookies {
            assert!(cookie.is_sensitive());
            if let Some(auth) = cookie.to_str().unwrap().split(';').next() {
                if auth.starts_with("AUTH=") {
                    self.auth = auth.into();
                }
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn adapter_runs_the_channel_with_rotated_cookies_and_rejects_redirects() {
    let (listener, adapter) = fixture();
    let endpoint = listener.local_addr().unwrap();
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let redirect = outside.local_addr().unwrap();
    let server = thread::spawn(move || {
        register(&listener);
        let (mut stream, handshake) = handshake(&listener);
        assert!(
            handshake
                .target
                .starts_with("/u/2/webchannel/events?VER=8&RID=")
        );
        assert!(
            handshake
                .target
                .ends_with("&CVER=22&%24req=count%3D1%26ofs%3D0%26req0_data%3D%255B%255D&SID=null")
        );
        let rid = parameter(&handshake.target, "RID").parse::<u64>().unwrap();
        assert!((10_001..=100_000).contains(&rid));
        assert!(
            parameter(&handshake.target, "zx")
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
        );
        assert_eq!(handshake.header("accept-encoding"), "gzip");
        write!(
            stream.get_mut(),
            "HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\nContent-Length: {}\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n",
            FRAME.len()
        ).unwrap();

        let (mut ping, request) = accept(&listener);
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            format!(
                "/u/2/webchannel/events?VER=8&RID={}&t=1&SID=synthetic&AID=0",
                rid + 1
            )
        );
        assert_eq!(request.header("cookie"), "AUTH=registered");
        assert_eq!(
            request.header("content-type"),
            "application/x-www-form-urlencoded"
        );
        let mut body = vec![0; request.header("content-length").parse().unwrap()];
        ping.read_exact(&mut body).unwrap();
        assert_eq!(
            &body,
            b"count=1&ofs=1&req0_data=%5Bnull%2C%5B1%2Cnull%2C1%2Cnull%2C1%2Ctrue%5D%5D"
        );
        // The server deliberately holds the forward response body while the
        // adapter reads the poll and reopens with its new authentication.
        ping.get_mut().write_all(
            b"HTTP/1.1 200 OK\r\nSet-Cookie: AUTH=forward; Path=/u/2/\r\nContent-Length: 999\r\n\r\n",
        ).unwrap();
        stream.get_mut().write_all(FRAME).unwrap();
        drop(stream);

        let (mut reopen, request) = accept(&listener);
        assert_eq!(request.method, "GET");
        assert!(
            request
                .target
                .starts_with("/u/2/webchannel/events?VER=8&RID=rpc&SID=synthetic&t=1&zx=")
        );
        assert!(request.target.ends_with("&CI=0&TYPE=xmlhttp&AID=17"));
        assert_eq!(request.header("cookie"), "AUTH=forward");
        write!(
            reopen.get_mut(),
            "HTTP/1.1 302 Found\r\nLocation: http://{redirect}/collect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ).unwrap();
        drop(ping);
    });
    let mut cookies = Cookies::new(endpoint);
    let (_stop, signals) = signals();
    let mut seen = Vec::new();
    let exit = time::timeout(
        Duration::from_secs(6),
        adapter.run(&mut cookies, signals, |batch| {
            seen.extend(batch.iter().map(|event| (event.aid, event.json.to_vec())));
            true
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        exit,
        Exit::Terminated(Termination::Channel(Failure::HttpStatus(302)))
    );
    assert_eq!(seen, vec![(17, r#"["message","🦊"]"#.as_bytes().to_vec())]);
    assert_eq!(cookies.rotated, [2, 1]);
    server.join().unwrap();
    outside.set_nonblocking(true).unwrap();
    assert_eq!(
        outside.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn shutdown_releases_a_held_poll_and_its_pending_ping_without_delivery() {
    let (listener, adapter) = fixture();
    let endpoint = listener.local_addr().unwrap();
    let (ping_started, started) = oneshot::channel();
    let server = thread::spawn(move || {
        register(&listener);
        let (mut poll, _) = handshake(&listener);
        poll.get_mut()
            .write_all(
                b"HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"held\"]]]\r\n\r\n",
            )
            .unwrap();
        let (mut ping, request) = accept(&listener);
        let mut body = vec![0; request.header("content-length").parse().unwrap()];
        ping.read_exact(&mut body).unwrap();
        ping_started.send(()).unwrap();
        let mut one = [0];
        assert_eq!(ping.read(&mut one).unwrap(), 0);
        assert_eq!(poll.read(&mut one).unwrap(), 0);
    });
    let (stop, signals) = signals();
    let mut cookies = Cookies::new(endpoint);
    let receive = adapter.run(&mut cookies, signals, |_| {
        panic!("no body before ping heads")
    });
    let stop = async {
        started.await.unwrap();
        drop(stop);
    };
    let (exit, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(receive, stop)
    })
    .await
    .unwrap();
    assert_eq!(exit.unwrap(), Exit::Cancelled);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn the_adapter_verifies_tls_and_handles_a_rejected_response_head() {
    let root = CertificateDer::from_pem_slice(include_bytes!(
        "../../tests/fixtures/channel-http/root.pem"
    ))
    .unwrap();
    let certificate = CertificateDer::from_pem_slice(include_bytes!(
        "../../tests/fixtures/channel-http/server.pem"
    ))
    .unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!(
        "../../tests/fixtures/channel-http/server-test-key.pem"
    ))
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root).unwrap();
    let tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let base = Url::parse(&format!("https://{endpoint}/u/2/")).unwrap();
    let adapter = WebChannelHttp::with_roots(base, "Synthetic Browser", roots).unwrap();
    let server = thread::spawn(move || {
        for (label, expected_cookie, head) in [
            ("register", "AUTH=original",
            b"HTTP/1.1 200 OK\r\nSet-Cookie: AUTH=tls; Secure; Path=/u/2/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()),
            ("events", "AUTH=tls",
            b"HTTP/1.1 401 Unauthorized\r\nX-HTTP-Initial-Response: {\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice())
        ] {
            let socket = accept_socket(&listener);
            let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
            let (mut stream, request) = read_request(rustls::StreamOwned::new(connection, socket));
            assert_eq!(request.target.split('?').next().unwrap(), format!("/u/2/webchannel/{label}"));
            assert_eq!(request.header("cookie"), expected_cookie);
            stream.get_mut().write_all(head).unwrap();
            stream.get_mut().flush().unwrap();
        }
        let socket = accept_socket(&listener);
        let connection = rustls::ServerConnection::new(tls).unwrap();
        let (mut stream, request) = read_request(rustls::StreamOwned::new(connection, socket));
        assert_eq!(
            request.target,
            "/u/2/api/get_server_time?c=1&rt=b&alt=proto&key=test"
        );
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=tls; COMPASS=new"
        );
        stream
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n\x08\x03")
            .unwrap();
        stream.get_mut().flush().unwrap();
    });
    let (_stop, signals) = signals();
    let mut cookies = Cookies::new(endpoint);
    let exit = time::timeout(
        Duration::from_secs(6),
        adapter.run(&mut cookies, signals, |_| {
            panic!("unauthorized stream must not deliver")
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        exit,
        Exit::Terminated(Termination::Channel(Failure::HttpStatus(401)))
    );
    assert_eq!(cookies.rotated, [1]);
    cookies.prefix = "/u/2/api/";
    let (_stop, shutdown) = watch::channel(false);
    let response = time::timeout(
        Duration::from_secs(6),
        adapter
            .rpc("test".into())
            .call(rpc_request("get_server_time", 32), &mut cookies, shutdown),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, [8, 3]);
    server.join().unwrap();
}

#[tokio::test]
async fn rpc_declares_the_length_of_an_empty_identity_post_before_transport() {
    let (listener, adapter) = fixture();
    let rpc = adapter.rpc("fixture".into());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let request = rpc
        .prepare(rpc_request("get_self_user_status", 32), &mut cookies)
        .unwrap();
    assert_eq!(request.headers().get("content-length").unwrap(), "0");
}

#[tokio::test]
async fn rpc_posts_protobuf_and_records_rotations_on_refusal_without_following_redirects() {
    let (listener, adapter) = fixture();
    let endpoint = listener.local_addr().unwrap();
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let destination = outside.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut first, request) = accept(&listener);
        assert_eq!(
            request.target,
            "/u/2/api/get_message?c=1&rt=b&alt=proto&key=a%20%2B%E9%9B%AA"
        );
        assert_eq!(request.method, "POST");
        assert_eq!(request.header("content-type"), "application/x-protobuf");
        assert_eq!(request.header("x-framework-xsrf-token"), "test-token");
        assert_eq!(
            request.header("x-goog-encode-response-if-executable"),
            "base64"
        );
        assert_eq!(request.header("user-agent"), "Synthetic Browser");
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=original; COMPASS=new"
        );
        assert_eq!(request.optional_header("referer"), None);
        let mut body = [0; 2];
        first.read_exact(&mut body).unwrap();
        assert_eq!(body, [0x08, 0x01]);
        first.get_mut().write_all(
            b"HTTP/1.1 403 Forbidden\r\nSet-Cookie: AUTH=new; Path=/u/2/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno",
        ).unwrap();
        drop(first);
        let (mut second, request) = accept(&listener);
        assert_eq!(
            request.target,
            "/u/2/api/get_message?c=2&rt=b&alt=proto&key=a%20%2B%E9%9B%AA"
        );
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=new; COMPASS=new"
        );
        assert_eq!(request.optional_header("x-framework-xsrf-token"), None);
        second
            .get_mut()
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nCA M=\r\n",
            )
            .unwrap();
        drop(second);
        let (mut third, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "c"), "3");
        assert_eq!(request.optional_header("x-framework-xsrf-token"), Some(""));
        write!(third.get_mut(),
            "HTTP/1.1 302 Found\r\nLocation: http://{destination}/collect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ).unwrap();
    });
    let rpc = adapter.rpc("a +雪".into());
    let mut cookies = Cookies::new(endpoint);
    cookies.prefix = "/u/2/api/";
    let (_stop, shutdown) = watch::channel(false);
    let mut first = rpc_request("get_message", 32);
    first.body = vec![8, 1];
    first.xsrf_token = Some("test-token");
    time::timeout(Duration::from_secs(6), async {
        let refusal = rpc
            .call(first, &mut cookies, shutdown.clone())
            .await
            .unwrap();
        assert_eq!(refusal.status, 403);
        assert_eq!(refusal.body, b"no");
        let response = rpc
            .call(
                rpc_request("get_message", 32),
                &mut cookies,
                shutdown.clone(),
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        let output: Vec<_> = response
            .candidates()
            .map(|(kind, bytes)| (kind, bytes.into_owned()))
            .collect();
        assert_eq!(
            output,
            [
                (RpcEncoding::Base64, vec![8, 3]),
                (RpcEncoding::Raw, b"CA M=\r\n".to_vec())
            ]
        );
        let redirect = RpcRequest {
            xsrf_token: Some(""),
            ..rpc_request("get_message", 0)
        };
        let redirect = rpc.call(redirect, &mut cookies, shutdown).await.unwrap();
        assert_eq!(redirect.status, 302);
        assert_eq!(redirect.candidates().count(), 0);
    })
    .await
    .unwrap();
    assert_eq!(cookies.rotated, [1]);
    outside.set_nonblocking(true).unwrap();
    assert!(
        matches!(outside.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn rpc_separates_withheld_requests_from_cancelled_and_oversized_exchanges() {
    let (listener, adapter) = fixture();
    let endpoint = listener.local_addr().unwrap();
    let rpc = adapter.rpc("fixture".into());
    let mut cookies = Cookies::new(endpoint);
    cookies.prefix = "/u/2/api/";
    let (stop, shutdown) = watch::channel(false);
    for invalid in [
        "",
        "../path",
        "https://example.test",
        "foo?x=1",
        "foo%2Fbar",
    ] {
        let result = rpc
            .call(rpc_request(invalid, 32), &mut cookies, shutdown.clone())
            .await;
        assert!(
            matches!(result, Err(error) if error == RpcError::InvalidRequest && error.definitely_not_sent())
        );
    }
    let (_cancelled, already_cancelled) = watch::channel(true);
    assert!(matches!(
        rpc.call(rpc_request("get_message", 32), &mut cookies, already_cancelled).await,
        Err(error) if error == RpcError::CancelledBeforeSend && error.definitely_not_sent()
    ));
    let invalid_token = RpcRequest {
        xsrf_token: Some("bad\nheader"),
        ..rpc_request("get_message", 32)
    };
    assert!(matches!(
        rpc.call(invalid_token, &mut cookies, shutdown.clone()).await,
        Err(error) if error == RpcError::RequestCredentials && error.definitely_not_sent()
    ));

    let (started, transmitted) = oneshot::channel();
    let server = thread::spawn(move || {
        let (mut large, request) = accept(&listener);
        assert_eq!(
            request.target.split('?').next(),
            Some("/u/2/api/get_message")
        );
        large.get_mut().write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nSet-Cookie: AUTH=oversize; Path=/u/2/\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
        ).unwrap();
        drop(large);
        let (mut stalled, request) = accept(&listener);
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=oversize; COMPASS=new"
        );
        started.send(()).unwrap();
        assert_eq!(stalled.read(&mut [0u8; 1]).unwrap(), 0);
    });
    time::timeout(Duration::from_secs(6), async {
        let large = rpc.call(rpc_request("get_message", 4), &mut cookies, shutdown.clone()).await;
        assert!(matches!(large, Err(error) if error == RpcError::ResponseTooLarge && !error.definitely_not_sent()));
        let (result, ()) = tokio::join!(
            rpc.call(rpc_request("get_message", 32), &mut cookies, shutdown),
            async {
                transmitted.await.unwrap();
                stop.send(true).unwrap();
            },
        );
        assert!(matches!(result, Err(error) if error == RpcError::Cancelled && !error.definitely_not_sent()));
    }).await.unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn rpc_request(method: &str, maximum_response_bytes: usize) -> RpcRequest<'_> {
    RpcRequest {
        method,
        body: Vec::new(),
        xsrf_token: None,
        maximum_response_bytes,
    }
}

#[test]
fn rpc_response_candidates_preserve_the_order_and_raw_fallback() {
    for (body, decoded) in [
        (b"AB==".as_slice(), Some(&[0][..])),
        (b"AA= =AAAA", Some(&[0][..])),
        (b"AAAA====", Some(&[0, 0, 0][..])),
        (b"AAAA====AAAA", None),
        (b"AAAA\x0b", None),
        (b"A=A=", None),
    ] {
        let response = RpcResponse {
            status: 200,
            body: body.to_vec(),
        };
        let mut candidates = response.candidates();
        if let Some(decoded) = decoded {
            let (encoding, bytes) = candidates.next().unwrap();
            assert_eq!(encoding, RpcEncoding::Base64);
            assert_eq!(bytes.as_ref(), decoded);
        }
        let (encoding, bytes) = candidates.next().unwrap();
        assert_eq!(encoding, RpcEncoding::Raw);
        assert_eq!(bytes.as_ref(), body);
        assert!(candidates.next().is_none());
    }
}

#[cfg(feature = "service-host")]
#[tokio::test]
async fn typed_readbacks_verify_a_forward_and_the_reactions_for_one_address() {
    use crate::service_wire::host::{GoogleMessageRead, GoogleReadError};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;

    let (listener, adapter) = fixture();
    let endpoint = listener.local_addr().unwrap();
    let get_request = [
        10, 25, 10, 18, 34, 16, 18, 5, 116, 111, 112, 105, 99, 26, 7, 10, 5, 10, 3, 111, 110, 101,
        18, 3, 109, 115, 103, 162, 6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
    ];
    let list_request = [
        10, 18, 34, 16, 18, 5, 116, 111, 112, 105, 99, 26, 7, 10, 5, 10, 3, 111, 110, 101, 16, 244,
        3, 162, 6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
    ];
    let forward = b"CnsKGQoSIhASBXRvcGljGgcKBQoDb25lEgNtc2cSCAoGCgRwZWVyGMCEn9Ht/5YDUgdIaSDwn6aKqgJBCikKHCIaEgxzb3VyY2UtdG9waWMaChoICgZzb3VyY2USCXNvdXJjZS1pZBDA5dXQ7f+WAzIJY29uZmlybWVkeAI=";
    let reactions = STANDARD.decode(b"CjkKGwoSIhASBXRvcGljGgcKBQoDb25lEgVvdGhlchIICgYKBHBlZXIYwISf0e3/lgNSB0hpIPCfpooKRQoZChIiEBIFdG9waWMaBwoFCgNvbmUSA21zZxIICgYKBHBlZXIYwISf0e3/lgNSB0hpIPCfpoqqAQsKBQoD4q2QEAQYAQ==").unwrap();
    let wrong = b"CnYKGQoSIhASBXN0YWxlGgcKBQoDb25lEgNtc2cSCAoGCgRwZWVyGMCEn9Ht/5YDUgdIaSDwn6aKqgI8CikKHCIaEgxzb3VyY2UtdG9waWMaChoICgZzb3VyY2USCXNvdXJjZS1pZBDA5dXQ7f+WAzIE8J+mingC";
    let server = thread::spawn(move || {
        for (method, expected, response) in [
            ("get_message", get_request.as_slice(), forward.as_slice()),
            (
                "list_messages",
                list_request.as_slice(),
                reactions.as_slice(),
            ),
            ("get_message", get_request.as_slice(), wrong.as_slice()),
        ] {
            let (mut connection, request) = accept(&listener);
            assert_eq!(
                request.target.split('?').next().unwrap(),
                format!("/u/2/api/{method}")
            );
            let mut body = vec![0; request.header("content-length").parse().unwrap()];
            connection.read_exact(&mut body).unwrap();
            assert_eq!(body, expected);
            write!(
                connection.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len(),
            )
            .unwrap();
            connection.get_mut().write_all(response).unwrap();
        }
    });
    let api = adapter.rpc("fixture".into());
    let mut cookies = Cookies::new(endpoint);
    cookies.prefix = "/u/2/api/";
    let (_stop, shutdown) = watch::channel(false);
    let forward =
        GoogleMessageRead::sparse_forward("space/one", "topic", "msg", 1_790_000_000_123_456)
            .unwrap();
    let reactions = GoogleMessageRead::reactions("space/one", "topic", "msg").unwrap();
    time::timeout(Duration::from_secs(6), async {
        let event = forward
            .fetch(&api, None, &mut cookies, shutdown.clone())
            .await
            .unwrap()
            .unwrap();
        let event = event.event();
        assert_eq!(event["type"], "messageUpdated");
        assert_eq!(event["message"]["id"], "msg");
        assert_eq!(
            event["message"]["content"]["forwarded"]["source"]["text"],
            "confirmed"
        );
        let event = reactions
            .fetch(&api, None, &mut cookies, shutdown.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event.event(),
            &json!({
                "type":"reactionChanged","messageID":"msg",
                "reactions":[{"count":4,"emoji":"⭐","includesMe":true}]
            })
        );
        assert!(matches!(
            forward.fetch(&api, None, &mut cookies, shutdown).await,
            Err(GoogleReadError::MismatchedMessage)
        ));
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[test]
fn channel_cookie_filter_keeps_other_scope_values_and_retry_delay_is_bounded() {
    assert_eq!(
        channel_cookie("COMPASS=a; S=1=2; COMPASS=b; SECOND=3").as_deref(),
        Some("S=1=2; SECOND=3")
    );
    assert_eq!(channel_cookie("COMPASS=a; COMPASS=b"), None);
    assert_eq!(backoff(1, 0), Duration::from_millis(500));
    assert_eq!(backoff(2, 250), Duration::from_millis(1250));
    assert_eq!(backoff(i64::MAX, 250), Duration::from_secs(32));
}

fn fixture() -> (TcpListener, WebChannelHttp) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = Url::parse(&format!("http://{}/u/2/", listener.local_addr().unwrap())).unwrap();
    let adapter = WebChannelHttp::new(base, "Synthetic Browser").unwrap();
    (listener, adapter)
}

fn signals() -> (watch::Sender<bool>, Signals) {
    let (stop, shutdown) = watch::channel(false);
    (
        stop,
        Signals {
            shutdown,
            reachable: None,
        },
    )
}

fn register(listener: &TcpListener) {
    register_with_auth(listener, "AUTH=original");
}

fn register_with_auth(listener: &TcpListener, previous: &str) {
    let (mut register, request) = accept(listener);
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/u/2/webchannel/register?ignore_compass_cookie=1"
    );
    assert_eq!(request.header("referer"), REFERER_VALUE);
    assert_eq!(request.header("user-agent"), "Synthetic Browser");
    assert_eq!(request.header("content-type"), "application/x-protobuf");
    assert_eq!(request.header("cookie"), previous);
    register.get_mut().write_all(
        b"HTTP/1.1 200 OK\r\nSet-Cookie: AUTH=registered; Path=/u/2/\r\nSet-Cookie: COMPASS=rotated; Path=/\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
    ).unwrap();
}

fn handshake(listener: &TcpListener) -> (BufReader<TcpStream>, Request) {
    let (socket, request) = accept(listener);
    assert_eq!(request.method, "GET");
    assert_eq!(request.header("cookie"), "AUTH=registered");
    (socket, request)
}

struct Request {
    method: String,
    target: String,
    headers: Vec<String>,
}

impl Request {
    fn header(&self, expected: &str) -> &str {
        self.optional_header(expected).unwrap()
    }

    fn optional_header(&self, expected: &str) -> Option<&str> {
        self.headers.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(expected).then_some(value.trim())
        })
    }
}

fn accept(listener: &TcpListener) -> (BufReader<TcpStream>, Request) {
    read_request(accept_socket(listener))
}

fn accept_socket(listener: &TcpListener) -> TcpStream {
    let (socket, _) = listener.accept().unwrap();
    let timeout = Some(Duration::from_secs(5));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    socket
}

fn read_request<S: Read>(socket: S) -> (BufReader<S>, Request) {
    let mut socket = BufReader::new(socket);
    let mut first = String::new();
    socket.read_line(&mut first).unwrap();
    let mut fields = first.split_whitespace();
    let method = fields.next().unwrap().into();
    let target = fields.next().unwrap().into();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        headers.push(line);
    }
    (
        socket,
        Request {
            method,
            target,
            headers,
        },
    )
}

fn parameter<'a>(target: &'a str, key: &str) -> &'a str {
    let (_, query) = target.split_once('?').unwrap();
    query
        .split('&')
        .find_map(|field| {
            let (name, value) = field.split_once('=')?;
            (name == key).then_some(value)
        })
        .unwrap()
}
