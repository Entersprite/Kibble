use super::{
    managed_call_driver::{control, device, next, read, report, signal},
    managed_calls::{direct_item, dm_address, group_reply_scoped},
    managed_commands::{assert_failure, context, receive, successful},
    managed_device_lifecycle::{
        device_body, media_offer, media_response, raw_state, register_body, registration,
        respond_meet, transition,
    },
    managed_directory::ready,
    managed_management::details_request_for_group,
    managed_meeting_links::{
        MeetingCookies, request as meet_request, resolve_request, shell, space,
    },
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};
use std::{net::SocketAddr, string::ToString};

const PROOF: &str = "SAPISID=push-proof; __Secure-3PAPISID=push-third";
const RESOLVED: &str = "https://meet.google.com/abc-defg-hij";
const RECEIVER: &str = "spaces/fictional/devices/receiver";
const REGISTER: &str = "MeetingDeviceService/CreateMeetingDevice";
const UPDATE: &str = "MeetingDeviceService/UpdateMeetingDevice";

#[tokio::test]
async fn incoming_watch_admits_only_the_current_offer_and_only_explicit_actions() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, transport) = fixture();
    let push = TcpListener::bind("127.0.0.1:0").unwrap();
    let meet = TcpListener::bind("127.0.0.1:0").unwrap();
    let push_endpoint = push.local_addr().unwrap();
    let meet_endpoint = meet.local_addr().unwrap();
    let transport = transport
        .with_meet_push_endpoint(Url::parse(&format!("http://{push_endpoint}/punctual/")).unwrap())
        .with_meet_endpoint(Url::parse(&format!("http://{meet_endpoint}")).unwrap());
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let chat = thread::spawn(move || chat_fixture(chat));
    let (resolving, held_resolution) = oneshot::channel();
    let meet = thread::spawn(move || meet_fixture(meet, resolving));
    let (network_ready, polling) = oneshot::channel();
    let (send, pushes) = mpsc::channel();
    let push = thread::spawn(move || {
        let mut poll = push_fixture(&push);
        network_ready.send(()).unwrap();
        for (aid, data) in pushes {
            let body = json!([[aid, data]]).to_string();
            let frame = format!("{}\n{body}", body.encode_utf16().count());
            for chunk in frame.as_bytes().chunks(23) {
                write!(poll, "{:x}\r\n", chunk.len()).unwrap();
                poll.write_all(chunk).unwrap();
                poll.write_all(b"\r\n").unwrap();
            }
            poll.flush().unwrap();
        }
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .control(|host| host.register_call_driver(device(), || {}))
        .unwrap()
        .unwrap();
    owner
        .start_loopback(
            bootstrap(),
            transport,
            PushCookies {
                meet: MeetingCookies::new(cookies, meet_endpoint),
                push: push_endpoint,
            },
        )
        .unwrap();

    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        owner.control(|host| host.commit_loopback_events("cache", "resolve-caller", &[
            br#"{"type":"membersResolved","members":[{"id":"peer","kind":"human","displayName":"Verified Peer"}]}"#,
        ], std::time::SystemTime::now().into())).unwrap().unwrap();
        let state = successful(receive(read(&owner, None)).await);
        let source = state["version"].as_str().unwrap().split_once(':').unwrap().0;
        polling.await.unwrap();
        let open = successful(receive(read(&owner, None)).await);
        assert_eq!(open["isListening"], false);
        assert_eq!(open["isListenerStarting"], true);

        send.send((1, update(true, vec![ring("old-offer", "unrelated", 2)]))).unwrap();
        let listening = after(&owner, &open).await;
        assert_eq!(listening["isListening"], true);
        assert!(listening.get("call").is_none());
        send.send((2, update(false, vec![ring("old-offer", "dm/pair", 2), ring("ended-offer", "dm/pair", 2)]))).unwrap();
        let called = after(&owner, &listening).await;
        let first = assert_offer(&called);
        assert!(!format!("{called}").contains("ended-offer"));
        send.send((3, update(false, vec![ended("ended-offer")]))).unwrap();
        let cleared = after(&owner, &called).await;
        assert!(cleared.get("call").is_none());
        assert_failure(receive(response(&owner, source, &first, "accept")).await, "staleCallSource");

        send.send((4, update(false, vec![ring("ended-offer", "dm/pair", 2), ring("decline-offer", "pair", 1)]))).unwrap();
        let called = after(&owner, &cleared).await;
        let decline_id = assert_offer(&called);
        let declined = successful(receive(response(&owner, source, &decline_id, "decline")).await);
        assert!(declined.get("call").is_none());
        assert_failure(receive(response(&owner, source, &decline_id, "decline")).await, "staleCallSource");
        assert!(owner.control(|host| host.next_call_work(&device())).unwrap().unwrap().is_none());

        send.send((5, update(false, vec![ring("interrupted-offer", "dm/pair", 2)]))).unwrap();
        let called = after(&owner, &declined).await;
        let interrupted = assert_offer(&called);
        let accepting = response(&owner, source, &interrupted, "accept");
        held_resolution.await.unwrap();
        send.send((6, update(false, vec![ended("interrupted-offer")]))).unwrap();
        assert_failure(receive(accepting).await, "staleCallSource");
        assert!(owner.control(|host| host.next_call_work(&device())).unwrap().unwrap().is_none());
        let finished = successful(receive(read(&owner, None)).await);
        assert_eq!(finished["call"]["phase"], "failed");

        send.send((7, update(false, vec![ring("accept-offer", "dm/pair", 2)]))).unwrap();
        let called = after(&owner, &finished).await;
        let join_id = assert_offer(&called);
        let pending = response(&owner, source, &join_id, "accept");
        let work = next(&owner).await;
        let joining = successful(receive(read(&owner, None)).await);
        assert_eq!(joining["call"]["phase"], "connecting");
        assert_eq!(joining["call"]["direction"], "incoming");
        assert_eq!(work["callID"], join_id);
        assert_eq!(work["url"], RESOLVED);
        assert_eq!(work["direct"]["ring"], false);
        assert_eq!(work["direct"]["incoming"], true);
        assert!(!format!("{work}").contains("receiver-client"));
        assert!(joining["call"].get("target").is_none());
        assert!(!format!("{joining}").contains("private-resolution-token"));
        signal(&owner, &work["ticket"], "device", "MediaSessionService/CreateMediaSession", media_offer()).await.unwrap();
        transition(&owner, &work["ticket"], REGISTER, "10;private-resolution-token",
            registration("receiver", false, false)).await.unwrap();
        report(&owner, json!({"ticket":work["ticket"],"kind":"progress","phase":"connected","muted":false}));
        report(&owner, json!({"ticket":work["ticket"],"kind":"outcome","command":work["command"],"accepted":true}));
        let accepted = successful(receive(pending).await);
        assert_eq!(accepted["call"]["phase"], "connected");
        assert_eq!(accepted["call"]["direction"], "incoming");
        assert_failure(receive(response(&owner, source, &join_id, "accept")).await, "deviceBusy");
        let stop = control(&owner, source, &join_id, "hangUp", None, "session");
        assert_eq!(next(&owner).await["kind"], "stop");
        transition(&owner, &work["ticket"], UPDATE, "10;private-resolution-token",
            json!({"kind":"leave","device":RECEIVER})).await.unwrap();
        report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
        assert_eq!(successful(receive(stop).await)["call"]["phase"], "ended");
        let paused = successful(receive(submit_control(&owner, "pause-listener", "controlCall",
            json!({"sourceID":source,"action":"pause"}), context("session"))).await);
        assert_eq!(paused["isListening"], false);
        assert_eq!(successful(receive(read(&owner, None)).await)["version"], paused["version"]);
    }).await.unwrap();

    owner.stop_google("cache".into()).unwrap();
    drop(send);
    tokio::task::spawn_blocking(move || {
        chat.join().unwrap();
        push.join().unwrap();
        meet.join().unwrap();
    })
    .await
    .unwrap();
}

async fn after(owner: &EmbeddedHost, previous: &Value) -> Value {
    successful(receive(read(owner, previous["version"].as_str())).await)
}

fn response(owner: &EmbeddedHost, source: &str, id: &str, action: &str) -> PendingRequest {
    submit_control(
        owner,
        "incoming-call",
        "controlCall",
        json!({"sourceID":source,"callID":id,"action":action}),
        context("session"),
    )
}

fn assert_offer(state: &Value) -> std::string::String {
    let call = &state["call"];
    assert_eq!(call["phase"], "incoming");
    assert_eq!(call["direction"], "incoming");
    assert_eq!(
        call["recipient"],
        json!({"conversationID":"dm/pair","memberID":"peer","displayName":"Verified Peer"})
    );
    assert!(!format!("{state}").contains("receiver-client"));
    assert!(!format!("{state}").contains("offer-reference"));
    call["id"].as_str().unwrap().into()
}

fn chat_fixture(chat: TcpListener) {
    let item = direct_item("peer");
    let mut poll = boot(&chat, false, core::slice::from_ref(&item));
    let (mut socket, request) = accept(&chat);
    assert_eq!(request.method, "GET");
    assert_eq!(request.target, "/u/2/app/home");
    assert!(request.header("cookie").contains("AUTH=registered"));
    reply(socket.get_mut(), br#"<script>window.WIZ_global_data = ({"qwAQke":"DynamiteWebUi","TyXQle":"1","wU9aJb":"push-key","pZ68sc":"push-project","ttqQxf":"private\u0000topic"})</script>"#, "");
    let dm = dm_address("pair");
    for _ in 0..3 {
        group_reply_scoped(&chat, &dm, &details_request_for_group(&dm), 1, 2, &[]);
        respond(
            &chat,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory_page(20, core::slice::from_ref(&item)),
        );
    }
    assert_eq!(poll.read(&mut [0]).unwrap(), 0);
}

fn meet_fixture(meet: TcpListener, resolving: oneshot::Sender<()>) {
    shell(&meet);
    let mut body = Vec::new();
    part(&mut body, 1, b"decline-offer");
    part(&mut body, 2, b"receiver-client");
    let mut receipt = body.clone();
    receipt.extend_from_slice(&[24, 1, 32, 2]);
    let mut log = meet_request(
        &meet,
        "MeetingInviteService/LogEvent",
        &receipt,
        None,
        Some("70;ring-token"),
    );
    reply(
        log.get_mut(),
        b"",
        "X-Goog-Meeting-Token: 71;rotated-receipt\r\n",
    );
    let mut decline = meet_request(
        &meet,
        "MeetingInviteService/DeclineMeetingInvite",
        &body,
        None,
        Some("71;rotated-receipt"),
    );
    reply(decline.get_mut(), b"", "");
    let mut held = resolve_request(&meet, "offer-reference");
    resolving.send(()).unwrap();
    assert_eq!(held.read(&mut [0]).unwrap(), 0);
    let mut joined = resolve_request(&meet, "offer-reference");
    reply(
        joined.get_mut(),
        space("abc-defg-hij", RESOLVED).as_bytes(),
        "X-Goog-Meeting-Token: 10;private-resolution-token\r\n",
    );
    media_response(&meet, "receiver");
    respond_meet(
        &meet,
        REGISTER,
        &register_body("receiver", false, Some(("accept-offer", "receiver-client"))),
        "10;private-resolution-token",
        &device_body(RECEIVER, 2, 0, 1, None),
        "",
    );
    respond_meet(
        &meet,
        UPDATE,
        &raw_state(RECEIVER, 6),
        "10;private-resolution-token",
        &device_body(RECEIVER, 6, 0, 1, None),
        "",
    );
}

fn push_fixture(push: &TcpListener) -> TcpStream {
    let (mut choose, request) = push_request(push);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/punctual/v1/chooseServer?key=push-key");
    assert_eq!(request.header("content-type"), "application/json+protobuf");
    let envelope = json!([
        null,
        null,
        null,
        [9, 5],
        null,
        [["push-project"], [null, 1], [[["private\0topic"]]]]
    ]);
    let mut body = vec![0; request.header("content-length").parse().unwrap()];
    choose.read_exact(&mut body).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!([envelope, null, null, 0, 0])
    );
    reply(choose.get_mut(), br#"["push-session",1]"#, "");
    let (mut open, request) = push_request(push);
    assert_eq!(request.method, "POST");
    assert!(request.target.starts_with(
        "/punctual/multi-watch/channel?VER=8&gsessionid=push-session&key=push-key&RID=1&CVER=22&zx="
    ));
    assert!(request.target.ends_with("&t=1"));
    assert_eq!(
        request.header("x-webchannel-content-type"),
        "application/json+protobuf"
    );
    let mut body = vec![0; request.header("content-length").parse().unwrap()];
    open.read_exact(&mut body).unwrap();
    let mut envelope = envelope.as_array().unwrap().clone();
    envelope.extend([Value::Null, Value::Null, json!(1)]);
    let form = Url::parse(&format!(
        "https://fixture.invalid/?{}",
        core::str::from_utf8(&body).unwrap()
    ))
    .unwrap();
    let values = form.query_pairs().collect::<Vec<_>>();
    assert_eq!(values[0].1, "1");
    assert_eq!(values[1].1, "0");
    assert_eq!(
        serde_json::from_str::<Value>(&values[2].1).unwrap(),
        json!([[[1, envelope, null, 1]]])
    );
    reply(
        open.get_mut(),
        b"",
        "X-HTTP-Initial-Response: [[0,[\"c\",\"push-sid\"]]]\r\n",
    );
    let (mut poll, request) = push_request(push);
    assert_eq!(request.method, "GET");
    assert!(
        request
            .target
            .contains("&SID=push-sid&AID=0&CI=0&TYPE=xmlhttp&zx=")
    );
    poll.get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    poll.into_inner()
}

fn push_request(push: &TcpListener) -> (BufReader<TcpStream>, Request) {
    let (socket, request) = accept(push);
    assert_eq!(request.header("cookie"), PROOF);
    assert_eq!(request.header("origin"), "https://chat.google.com");
    assert_eq!(request.header("x-goog-authuser"), "2");
    let authentication = request.header("authorization");
    assert!(authentication.starts_with("SAPISIDHASH "));
    assert!(authentication.contains(" SAPISID3PHASH "));
    (socket, request)
}

fn update(start: bool, entries: Vec<Vec<u8>>) -> Value {
    let start = if start { json!([]) } else { Value::Null };
    let changes: Vec<_> = entries
        .into_iter()
        .map(|body| json!([null, STANDARD.encode(body), "1", null, null, []]))
        .collect();
    json!([[[[1, [start, [changes]]]]]])
}

fn ring(id: &str, dm: &str, source: u64) -> Vec<u8> {
    let mut body = Vec::new();
    part(&mut body, 1, id.as_bytes());
    part(&mut body, 2, b"offer-reference");
    number(&mut body, 4, 1);
    part(&mut body, 7, b"70;ring-token");
    part(&mut body, 8, b"receiver-client");
    part(&mut body, 11, dm.as_bytes());
    number(&mut body, 12, 2);
    number(&mut body, 18, source);
    let mut wrapper = Vec::new();
    part(&mut wrapper, 1, &body);
    wrapper
}

fn ended(id: &str) -> Vec<u8> {
    let mut body = Vec::new();
    part(&mut body, 1, id.as_bytes());
    let mut wrapper = Vec::new();
    part(&mut wrapper, 2, &body);
    wrapper
}

struct PushCookies {
    meet: MeetingCookies,
    push: SocketAddr,
}

impl CookieStore for PushCookies {
    fn cookie_header(
        &mut self,
        url: &Url,
    ) -> Result<Option<std::string::String>, CredentialUnavailable> {
        if url.port() == Some(self.push.port()) {
            assert!(url.query().is_none());
            return Ok(Some(PROOF.into()));
        }
        self.meet.cookie_header(url)
    }

    fn absorb(&mut self, url: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        self.meet.absorb(url, fields)
    }
}
