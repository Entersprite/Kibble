use super::*;
use crate::{
    service_wire::{
        EventPage, RegistryLinkHistory,
        host::{
            ControlHost, GoogleLiveError, GoogleLiveSession, GoogleRecoveryTarget, LiveEventPoll,
            ProviderDelivery, ProviderIngressError, Session,
        },
    },
    storage::{Database, Error as StorageError, RegistryAccount},
};
use chrono::{DateTime, Utc};
use core::cell::RefCell;
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
};

mod attachment;
mod download;
mod recovery;
mod startup;
mod writes;

const REACTION_REPLY: &[u8] =
    b"CkgKHgoTIhESBnRocmVhZBoHCgUKA29uZRIHbWVzc2FnZRIICgYKBHBlZXIYwISf0e3/lgNSB0hpIPCfpoqqAQkKBQoD4q2QEAI=";
const FORWARD_REPLY: &[u8] =
    b"CpABCiYKEyIREgZ0aHJlYWQaBwoFCgNvbmUSD3BlbmRpbmctZm9yd2FyZBIICgYKBHBlZXIYwISf0e3/lgNSB0hpIPCfpoqqAkkKKQocIhoSDHNvdXJjZS10b3BpYxoKGggKBnNvdXJjZRIJc291cmNlLWlkEMDl1dDt/5YDMhFhdHRhY2hlZCBzbmFwc2hvdHgC";
const EVENTS: &[u8] = br#"{"header":{"version":{"major":1,"minor":0},"requestID":"read",
    "accountID":"cache","accountRevision":"initial:cache"},"operation":"readEvents","payload":{"limit":16}}"#;
const TRUSTED: Session<'_> = Session {
    principal: "owner",
    device: "device",
    session: "session",
    account_grants: &["cache"],
    all_accounts: false,
    can_link: false,
};

#[tokio::test]
async fn opened_channel_holds_the_prefix_and_reopens_at_the_committed_aid() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let local = listener.local_addr().unwrap();
    let mut cookies = Cookies::new(local);
    cookies.prefix = "/u/2/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    let (_stop, signals) = signals();
    let competing_shutdown = signals.shutdown.clone();
    let recovery_shutdown = signals.shutdown.clone();
    let (started, in_rpc) = oneshot::channel();
    let (continue_rpc, permitted) = mpsc::channel();
    let (reopened, committed_aid) = oneshot::channel();
    let server = thread::spawn(move || {
        open_poll(&listener, &delivery(true));
        let mut reaction = next_rpc(&listener, "list_messages", "AUTH=registered");
        started.send(()).unwrap();
        permitted.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(
            reaction.get_mut(),
            REACTION_REPLY,
            "Set-Cookie: AUTH=rpc; Path=/u/2/\r\n",
        );

        // A second request for the duplicate reaction would arrive here.
        let mut forward = next_rpc(&listener, "get_message", "AUTH=rpc");
        reply(forward.get_mut(), FORWARD_REPLY, "");

        let (mut reopen, request) = accept(&listener);
        assert!(
            request
                .target
                .starts_with("/u/2/webchannel/events?VER=8&RID=rpc&SID=synthetic&")
        );
        assert_eq!(request.header("cookie"), "AUTH=rpc");
        reopened
            .send(parameter(&request.target, "AID").parse::<i64>().unwrap())
            .unwrap();
        let stop = frame(&json!([[29, ["stop"]]]));
        reply(reopen.get_mut(), &stop, "");
        let (mut catch_up, body) = next_rpc_with_body(&listener, "catch_up_group", "AUTH=rpc");
        assert_eq!(
            body,
            [
                10, 7, 10, 5, 10, 3, 111, 110, 101, 18, 4, 8, 18, 16, 30, 24, 100, 32, 232, 7, 162,
                6, 9, 16, 3, 24, 138, 205, 255, 142, 131, 71,
            ]
        );
        reply(catch_up.get_mut(), &recovery::page(1, &[]), "");
    });
    let (exit, ()) = time::timeout(Duration::from_secs(8), async {
        tokio::join!(scope.run(&transport, &mut cookies, signals, now), async {
            in_rpc.await.unwrap();
            assert!(matches!(events.try_next(), LiveEventPoll::Pending));
            assert_eq!(sequence(&host), 1);
            assert_eq!(recovery::raw_cursor(&host, &provider), recovery::CURSOR);
            let mut competing_cookies = Cookies::new(local);
            assert_eq!(
                scope
                    .run(
                        &transport,
                        &mut competing_cookies,
                        Signals {
                            shutdown: competing_shutdown,
                            reachable: None,
                        },
                        now
                    )
                    .await,
                Err(GoogleLiveError::AlreadyRunning)
            );
            continue_rpc.send(()).unwrap();
            assert_eq!(committed_aid.await.unwrap(), 22);
            let LiveEventPoll::Frame(frame) = events.try_next() else {
                panic!("reopen acknowledged before the journal delivered");
            };
            let page = EventPage::decode(&frame).unwrap();
            assert_eq!(page.checkpoint.sequence, 5);
            let payloads: Vec<Value> = page
                .events
                .iter()
                .map(|event| serde_json::from_str(event.event.get()).unwrap())
                .collect();
            assert_eq!(payloads[0]["type"], "messageReceived");
            assert_eq!(payloads[1]["type"], "reactionChanged");
            assert_eq!(payloads[2], payloads[1]);
            assert_eq!(payloads[3]["type"], "messageReceived");
            assert_eq!(
                payloads[3]["message"]["content"]["forwarded"]["source"]["text"],
                "attached snapshot"
            );
            let cursor = recovery::cursor(&host, &provider);
            assert_eq!(cursor["user"], 9_007_199_254_740_993i64);
            assert_eq!(cursor["groups"], json!({"space/one": 18}));
        })
    })
    .await
    .unwrap();
    assert_eq!(
        exit,
        Ok(Exit::Terminated(Termination::Channel(
            Failure::ServerStopped
        )))
    );
    drop(host);
    let reopened = RefCell::new(directory.host());
    let provider = reopened.borrow_mut().open_provider("cache", now()).unwrap();
    assert_eq!(
        recovery::cursor(&reopened, &provider)["groups"],
        json!({"space/one": 18})
    );
    let scope = GoogleLiveSession {
        host: &reopened,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    assert_eq!(
        time::timeout(
            Duration::from_secs(6),
            scope.recover(
                &transport,
                &mut cookies,
                recovery_shutdown,
                GoogleRecoveryTarget::Group {
                    conversation: "space/one",
                    through: 30
                },
                now()
            )
        )
        .await
        .unwrap(),
        Ok(())
    );
    assert_eq!(
        recovery::cursor(&reopened, &provider)["groups"],
        json!({"space/one": 30})
    );
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn ambiguous_group_delivery_keeps_the_recovery_cursor() {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: None,
    };
    let (_stop, signals) = signals();
    let server = thread::spawn(move || {
        let read = |id| json!([{"12":3,"3":[[[id]],"1790000000123456"]}]);
        let mixed = json!([{"6":[95],"7":[90],"8":[read("one"),read("two")]}]);
        let unscoped = json!([{"7":[91],"8":[{"12":83,"conversationID":"space/one"}]}]);
        let stale = json!([{"6":[9]}]);
        open_poll(
            &listener,
            &frame(&json!([[2, [[mixed]]], [3, [[unscoped]]], [4, [[stale]]]])),
        );
        let (mut reopen, request) = accept(&listener);
        assert_eq!(parameter(&request.target, "AID"), "4");
        reply(reopen.get_mut(), &frame(&json!([[5, ["stop"]]])), "");
    });
    let exit = time::timeout(
        Duration::from_secs(6),
        scope.run(&transport, &mut cookies, signals, now),
    )
    .await
    .unwrap();
    assert_eq!(
        exit,
        Ok(Exit::Terminated(Termination::Channel(
            Failure::ServerStopped
        )))
    );
    assert_eq!(sequence(&host), 4);
    assert_eq!(recovery::raw_cursor(&host, &provider), recovery::CURSOR);
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancellation_drops_a_pending_readback_and_its_uncommitted_prefix() {
    interrupts_readback(false).await;
}

#[tokio::test]
async fn recovery_advance_fences_a_readback_that_was_already_in_flight() {
    interrupts_readback(true).await;
}

async fn interrupts_readback(recover: bool) {
    let directory = Directory::new();
    let host = RefCell::new(directory.host());
    let provider = recovery::seed(&host);
    let events = host
        .borrow_mut()
        .open_live_events(EVENTS, TRUSTED, now())
        .unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let scope = GoogleLiveSession {
        host: &host,
        provider: &provider,
        api_key: "fixture",
        xsrf_token: Some("test"),
    };
    let (stop, signals) = signals();
    let (started, in_rpc) = oneshot::channel();
    let (continue_rpc, permitted) = mpsc::channel();
    let server = thread::spawn(move || {
        open_poll(&listener, &delivery(false));
        let mut read = next_rpc(&listener, "get_message", "AUTH=registered");
        started.send(()).unwrap();
        if recover {
            permitted.recv_timeout(Duration::from_secs(5)).unwrap();
            reply(read.get_mut(), FORWARD_REPLY, "");
        } else {
            assert_eq!(read.read(&mut [0u8; 1]).unwrap(), 0);
        }
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let (exit, ()) = time::timeout(Duration::from_secs(6), async {
        tokio::join!(scope.run(&transport, &mut cookies, signals, now), async {
            in_rpc.await.unwrap();
            assert_eq!(sequence(&host), 1);
            assert_eq!(recovery::raw_cursor(&host, &provider), recovery::CURSOR);
            if recover {
                host.borrow_mut()
                    .commit_provider(
                        &provider,
                        &ProviderDelivery {
                            id: "recovery",
                            events: &[],
                            previous_checkpoint: Some(recovery::CURSOR),
                            checkpoint: Some(b"advanced"),
                            is_live: false,
                        },
                        now(),
                    )
                    .unwrap();
                continue_rpc.send(()).unwrap();
            } else {
                stop.send(true).unwrap();
            }
        })
    })
    .await
    .unwrap();
    if recover {
        assert_eq!(
            exit,
            Err(GoogleLiveError::Ingress(ProviderIngressError::Storage(
                StorageError::ResynchronizationRequired
            )))
        );
        assert_eq!(
            host.borrow_mut()
                .provider_checkpoint(&provider)
                .unwrap()
                .as_deref(),
            Some(b"advanced".as_slice())
        );
    } else {
        assert_eq!(exit, Ok(Exit::Cancelled));
        assert_eq!(recovery::raw_cursor(&host, &provider), recovery::CURSOR);
    }
    assert_eq!(sequence(&host), 1);
    assert!(matches!(events.try_next(), LiveEventPoll::Pending));
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_790_000_000, 0).unwrap()
}

fn sequence(host: &RefCell<ControlHost>) -> u64 {
    let page = host
        .borrow_mut()
        .event_page(EVENTS, TRUSTED, now())
        .unwrap();
    EventPage::decode(&page).unwrap().checkpoint.sequence
}

fn delivery(reactions: bool) -> Vec<u8> {
    let address = |id| json!([[null, null, null, [null, "thread", [["one"]]]], id]);
    let sparse = json!([{"7":{"1":17},"8":[[{"12":6,"6":[[{
        "1":address("pending-forward"),"2":[["peer"]],"3":"1790000000123456","11":[[28]]
    }]]}]]}]);
    if !reactions {
        return frame(&json!([[22, [[sparse]]]]));
    }
    let original = json!([{"6":["9007199254740993"],"7":[0],"8":[
        [{"12":6,"6":[[{"1":address("message"),"2":[["peer"]],"3":"1790000000123456","10":"Hello"}]]}],
        [{"12":24,"22":[address("message")]}],
    ]}]);
    let duplicate =
        json!([null, null, null, null, null, null, [18], [[{"12":24,"22":[address("message")]}]]]);
    frame(&json!([
        [17, [[original]]],
        [19, [[duplicate]]],
        [22, [[sparse]]]
    ]))
}

fn frame(value: &Value) -> Vec<u8> {
    let serialized = serde_json::to_string(value).unwrap();
    format!("{}\n{serialized}", serialized.encode_utf16().count()).into_bytes()
}

fn open_poll(listener: &TcpListener, body: &[u8]) {
    open_poll_with_session(listener, "AUTH=original", "synthetic", body);
}

fn open_poll_with_session(listener: &TcpListener, previous: &str, sid: &str, body: &[u8]) {
    register_with_auth(listener, previous);
    let (mut poll, _) = handshake(listener);
    let extra = format!("X-HTTP-Initial-Response: [[0,[\"c\",\"{sid}\"]]]\r\n");
    reply(poll.get_mut(), body, &extra);
    drop(poll);
    let (mut ping, request) = accept(listener);
    assert_eq!(request.method, "POST");
    assert_eq!(parameter(&request.target, "AID"), "0");
    assert_eq!(parameter(&request.target, "SID"), sid);
    let mut body = vec![0; request.header("content-length").parse().unwrap()];
    ping.read_exact(&mut body).unwrap();
    reply(ping.get_mut(), &[], "");
}

fn next_rpc(listener: &TcpListener, method: &str, auth: &str) -> BufReader<TcpStream> {
    next_rpc_with_body(listener, method, auth).0
}

fn next_rpc_with_body(
    listener: &TcpListener,
    method: &str,
    auth: &str,
) -> (BufReader<TcpStream>, Vec<u8>) {
    let (mut socket, request) = accept(listener);
    assert_eq!(
        request.target.split_once('?').unwrap().0,
        format!("/u/2/api/{method}")
    );
    assert_eq!(
        request.header("cookie"),
        format!("COMPASS=old; {auth}; COMPASS=new")
    );
    assert_eq!(request.header("x-framework-xsrf-token"), "test");
    let mut body = vec![
        0;
        request
            .optional_header("content-length")
            .map_or(0, |length| length.parse().unwrap())
    ];
    socket.read_exact(&mut body).unwrap();
    (socket, body)
}

fn reply(socket: &mut TcpStream, body: &[u8], extra: &str) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
}

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("kibble-google-live-{}", uuid::Uuid::new_v4())))
    }

    fn host(&self) -> ControlHost {
        self.seed_registry();
        let service = self.0.join("service/Y2FjaGU=");
        fs::create_dir_all(&service).unwrap();
        let mut account = database(&service.join("service.sqlite"));
        account
            .write(|storage| {
                storage.initialize_account_database(b"live-stream")?;
                storage.initialize_notifications(b"device")
            })
            .unwrap();
        ControlHost::open_writable(&self.0, "fixture".into()).unwrap()
    }

    fn seed_registry(&self) {
        fs::create_dir_all(&self.0).unwrap();
        let mut registry = database(&self.0.join("registry.sqlite"));
        registry
            .write(|storage| {
                storage.initialize_registry(&mut RegistryLinkHistory::default())?;
                storage.save_registry_account(
                    &RegistryAccount {
                        id: b"cache",
                        principal: b"owner",
                        identity: b"self",
                    },
                    br#"{"id":"cache","principalID":"owner","selfID":"self","label":"Fixture",
                    "credentialGeneration":"test","isEnabled":true,"isRemoving":false}"#,
                    false,
                    |a, b| a == b,
                )
            })
            .unwrap();
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn database(path: &Path) -> Database {
    Database::open(&CString::new(path.to_str().unwrap()).unwrap()).unwrap()
}
