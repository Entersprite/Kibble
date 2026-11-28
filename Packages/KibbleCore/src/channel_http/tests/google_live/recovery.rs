use super::*;
use crate::service_wire::host::{GoogleRecoveryError, GoogleRecoveryTarget, ProviderHandle};
use base64::{Engine, engine::general_purpose::STANDARD};
use prost_reflect::prost::encoding::{WireType, encode_key, encode_varint};

pub(super) const CURSOR: &[u8] =
    br#"{"baseline":true,"groups":{"space\/one":7},"identity":"self","user":10,"version":1}"#;
const FOREIGN: &[u8] =
    br#"{"baseline":true,"groups":{"space\/one":7},"identity":"previous","user":10,"version":1}"#;

#[tokio::test]
async fn user_catch_up_commits_ordered_pages_and_resumes_the_swift_cursor() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    let (_stop, signals) = signals();
    let (requested, next_page) = oneshot::channel();
    let (release, permitted) = mpsc::channel();
    let opaque = message_event(6, 12, "one", "first", true);
    let expected_opaque = STANDARD.encode(&opaque);
    let server = thread::spawn(move || {
        let mut first = request(
            &listener,
            "catch_up_user",
            &[
                10, 4, 8, 10, 16, 20, 16, 100, 24, 232, 7, 162, 6, 9, 16, 3, 24, 138, 205, 255,
                142, 131, 71,
            ],
        );
        reply(
            first.get_mut(),
            &page(2, &[message_event(6, 13, "one", "second", false), opaque]),
            "",
        );
        let mut second = request(
            &listener,
            "catch_up_user",
            &[
                10, 4, 8, 13, 16, 20, 16, 100, 24, 232, 7, 162, 6, 9, 16, 3, 24, 138, 205, 255,
                142, 131, 71,
            ],
        );
        requested.send(()).unwrap();
        permitted.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            second.get_mut(),
            STANDARD
                .encode(page(1, &[message_event(6, 18, "one", "third", false)]))
                .as_bytes(),
            "",
        );
    });
    let (result, ()) = time::timeout(Duration::from_secs(7), async {
        tokio::join!(
            scope.recover(
                &transport,
                &mut cookies,
                signals.shutdown,
                GoogleRecoveryTarget::User { through: 20 },
                now()
            ),
            async {
                next_page.await.unwrap();
                assert_eq!(sequence(&host), 4);
                assert_eq!(cursor(&host, &provider)["user"], 13);
                let result = next_events(&events);
                assert_eq!(result[0]["message"]["id"], "first");
                assert_eq!(
                    result[1],
                    json!({"type":"googlechat.recovery.unmapped","protobuf":expected_opaque})
                );
                assert_eq!(result[2]["message"]["id"], "second");
                release.send(()).unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(result, Ok(()));
    assert_eq!(
        cursor(&host, &provider),
        json!({
            "version":1,"identity":"self","baseline":true,"user":20,"groups":{"space/one":7}
        })
    );
    assert_eq!(next_events(&events)[0]["message"]["id"], "third");
    assert_eq!(sequence(&host), 5);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn group_recovery_rejects_unproved_progress_and_scopes_expired_history() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        let request_bytes = [
            10, 7, 10, 5, 10, 3, 111, 110, 101, 18, 4, 8, 7, 16, 30, 24, 100, 32, 232, 7, 162, 6,
            9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
        ];
        for response in [
            page(2, &[]),
            page(2, &[message_event(7, 30, "one", "unproved-end", false)]),
            page(
                1,
                &[message_event(7, 9, "other", "wrong-conversation", false)],
            ),
            page(5, &[]),
        ] {
            let mut socket = request(&listener, "catch_up_group", &request_bytes);
            reply(socket.get_mut(), &response, "");
        }
    });
    let target = GoogleRecoveryTarget::Group {
        conversation: "space/one",
        through: 30,
    };
    replace_cursor(&host, &provider, "foreign-cursor", CURSOR, FOREIGN);
    assert_eq!(
        scope
            .recover(
                &transport,
                &mut cookies,
                signals.shutdown.clone(),
                target,
                now()
            )
            .await,
        Err(GoogleRecoveryError::AccountMismatch)
    );
    assert_eq!(raw_cursor(&host, &provider), FOREIGN);
    replace_cursor(&host, &provider, "restore-cursor", FOREIGN, CURSOR);
    time::timeout(Duration::from_secs(7), async {
        for expected in [
            GoogleRecoveryError::NoProgress,
            GoogleRecoveryError::InvalidResponse,
            GoogleRecoveryError::InvalidResponse,
        ] {
            assert_eq!(
                scope
                    .recover(
                        &transport,
                        &mut cookies,
                        signals.shutdown.clone(),
                        target,
                        now()
                    )
                    .await,
                Err(expected)
            );
            assert_eq!(sequence(&host), 1);
            assert_eq!(raw_cursor(&host, &provider), CURSOR);
            assert!(matches!(events.try_next(), LiveEventPoll::Pending));
        }
        assert_eq!(
            scope
                .recover(&transport, &mut cookies, signals.shutdown, target, now())
                .await,
            Ok(())
        );
    })
    .await
    .unwrap();
    assert_eq!(
        next_events(&events),
        [json!({"type":"historyInvalidated","conversationIDs":["space/one"]})]
    );
    assert_eq!(cursor(&host, &provider)["groups"]["space/one"], 30);
    assert_eq!(cursor(&host, &provider)["user"], 10);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn recovery_invalidates_an_unconfirmed_reaction_before_advancing_its_revision() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/api/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        let mut catch_up = request(
            &listener,
            "catch_up_user",
            &[
                10, 4, 8, 10, 16, 20, 16, 100, 24, 232, 7, 162, 6, 9, 16, 3, 24, 138, 205, 255,
                142, 131, 71,
            ],
        );
        let (group, address) = message_address("one", "absent");
        let mut reaction = Vec::new();
        part(&mut reaction, 1, &address);
        let mut body = Vec::new();
        number(&mut body, 12, 24);
        part(&mut body, 22, &reaction);
        let mut event = Vec::new();
        part(&mut event, 1, &group);
        part(&mut event, 4, &body);
        part(&mut event, 6, &[8, 11]);
        reply(catch_up.get_mut(), &page(1, &[event]), "");
        let mut messages = request(
            &listener,
            "list_messages",
            &[
                10, 19, 34, 17, 18, 6, 116, 104, 114, 101, 97, 100, 26, 7, 10, 5, 10, 3, 111, 110,
                101, 16, 244, 3, 162, 6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
            ],
        );
        reply(messages.get_mut(), b"\x20\x01", "");
    });
    assert_eq!(
        time::timeout(
            Duration::from_secs(6),
            scope.recover(
                &transport,
                &mut cookies,
                signals.shutdown,
                GoogleRecoveryTarget::User { through: 20 },
                now()
            )
        )
        .await
        .unwrap(),
        Ok(())
    );
    assert_eq!(
        next_events(&events),
        [json!({"type":"historyInvalidated","conversationIDs":["space/one"]})]
    );
    assert_eq!(cursor(&host, &provider)["user"], 20);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn replace_cursor(
    host: &RefCell<ControlHost>,
    provider: &ProviderHandle,
    id: &str,
    before: &[u8],
    after: &[u8],
) {
    host.borrow_mut()
        .commit_provider(
            provider,
            &ProviderDelivery {
                id,
                events: &[],
                previous_checkpoint: Some(before),
                checkpoint: Some(after),
                is_live: false,
            },
            now(),
        )
        .unwrap();
}

pub(super) fn seed(host: &RefCell<ControlHost>) -> ProviderHandle {
    let provider = host.borrow_mut().open_provider("cache", now()).unwrap();
    host.borrow_mut().commit_provider(&provider, &ProviderDelivery {
        id: "swift-checkpoint",
        events: &[br#"{"type":"conversationsChanged","conversations":[{"id":"space/one","kind":"space"}]}"#],
        previous_checkpoint: None,
        checkpoint: Some(CURSOR),
        is_live: false,
    }, now()).unwrap();
    provider
}

pub(super) fn raw_cursor(host: &RefCell<ControlHost>, provider: &ProviderHandle) -> Vec<u8> {
    host.borrow_mut()
        .provider_checkpoint(provider)
        .unwrap()
        .unwrap()
}

pub(super) fn cursor(host: &RefCell<ControlHost>, provider: &ProviderHandle) -> Value {
    serde_json::from_slice(&raw_cursor(host, provider)).unwrap()
}

fn next_events(stream: &crate::service_wire::host::LiveEventStream) -> Vec<Value> {
    let LiveEventPoll::Frame(frame) = stream.try_next() else {
        panic!("recovery page did not publish");
    };
    EventPage::decode(&frame)
        .unwrap()
        .events
        .iter()
        .map(|event| {
            assert!(!event.is_live_arrival);
            serde_json::from_str(event.event.get()).unwrap()
        })
        .collect()
}

fn request(listener: &TcpListener, method: &str, expected: &[u8]) -> BufReader<TcpStream> {
    let (mut socket, read) = accept(listener);
    assert_eq!(
        read.target.split_once('?').unwrap().0,
        format!("/u/2/api/{method}")
    );
    assert_eq!(
        read.header("cookie"),
        "COMPASS=old; AUTH=original; COMPASS=new"
    );
    assert_eq!(read.header("x-framework-xsrf-token"), "test");
    let mut body = vec![0; read.header("content-length").parse().unwrap()];
    socket.read_exact(&mut body).unwrap();
    assert_eq!(body, expected);
    socket
}

pub(super) fn part(output: &mut Vec<u8>, tag: u32, bytes: &[u8]) {
    encode_key(tag, WireType::LengthDelimited, output);
    encode_varint(bytes.len() as u64, output);
    output.extend_from_slice(bytes);
}

pub(super) fn number(output: &mut Vec<u8>, tag: u32, value: u64) {
    encode_key(tag, WireType::Varint, output);
    encode_varint(value, output);
}

pub(super) fn page(status: u64, events: &[Vec<u8>]) -> Vec<u8> {
    let mut output = Vec::new();
    for event in events {
        part(&mut output, 1, event);
    }
    number(&mut output, 2, status);
    output
}

pub(super) fn message_event(
    revision_field: u32,
    revision: u64,
    space: &str,
    id: &str,
    opaque: bool,
) -> Vec<u8> {
    let (group, address) = message_address(space, id);
    let mut message = Vec::new();
    part(&mut message, 1, &address);
    number(&mut message, 3, 1_790_000_000_123_456);
    part(&mut message, 10, b"synthetic");
    let mut posted = Vec::new();
    part(&mut posted, 1, &message);
    let mut body = Vec::new();
    part(&mut body, 6, &posted);
    number(&mut body, 12, 6);
    let mut header = Vec::new();
    number(&mut header, 1, revision);
    let mut event = Vec::new();
    part(&mut event, 1, &group);
    part(&mut event, 4, &body);
    part(&mut event, revision_field, &header);
    if opaque {
        number(&mut event, 590, 93);
    }
    event
}

fn message_address(space: &str, id: &str) -> (Vec<u8>, Vec<u8>) {
    let mut space_id = Vec::new();
    part(&mut space_id, 1, space.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &space_id);
    let mut topic = Vec::new();
    part(&mut topic, 2, b"thread");
    part(&mut topic, 3, &group);
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic);
    let mut address = Vec::new();
    part(&mut address, 1, &parent);
    part(&mut address, 2, id.as_bytes());
    (group, address)
}
