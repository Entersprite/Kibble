use super::{
    managed_call_driver::{control, device, next, read, report, send_signal, signal},
    managed_commands::{context, receive, successful},
    managed_directory::ready,
    managed_meeting_links::{MeetingCookies, request as meet_request, resolve_request, space},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::{
    service::Failure,
    service_wire::host::{BinaryReply, EndpointError, runtime::EmbeddedHost},
};

mod activities;

const CODE: &str = "abc-defg-hij";
const LINK: &str = "https://meet.google.com/abc-defg-hij";
const CALL: &str = "c9cee47a-a53f-4328-9a62-f0cfc15173cc";
const SPACE: &str = "spaces/fictional";
const MAIN: &str = "spaces/fictional/devices/main";
const DISPLAY: &str = "spaces/fictional/devices/presenter";
const FOREIGN: &str = "spaces/different/devices/main";
const PEER: &str = "spaces/fictional/devices/peer";
const GUEST: &str = "spaces/fictional/devices/guest";
const OTHER_GUEST: &str = "spaces/fictional/devices/second-guest";
const MEDIA: &str = "MediaSessionService/CreateMediaSession";
const REGISTER: &str = "MeetingDeviceService/CreateMeetingDevice";
const UPDATE: &str = "MeetingDeviceService/UpdateMeetingDevice";
const BULK: &str = "MeetingDeviceService/BulkUpdateMeetingDevices";
const SECONDARY: &str = "MeetingDeviceService/CreateTokenForSecondary";
const SYNC: &str = "MeetingSpaceService/SyncMeetingSpaceCollections";
const TOKEN: &str = "device-fixture-token";
const CHILD_TOKEN: &str = "41;presentation";
const MEDIA_OFFER: &[u8] = b"\x0a\x06\x1a\x04\x0a\x02\x08\x01";

#[tokio::test]
async fn rust_device_lifecycle_owns_scoped_payloads_receipts_and_cleanup() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, transport) = fixture();
    let meet = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = meet.local_addr().unwrap();
    let transport =
        transport.with_meet_endpoint(Url::parse(&format!("http://{endpoint}")).unwrap());
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&chat, false, &[world_item("one", 30, false)]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let (starting_update, update_started) = oneshot::channel();
    let (resume, held) = mpsc::channel();
    let meet = thread::spawn(move || meet_fixture(&meet, starting_update, held));
    owner
        .control(|host| host.register_call_driver(device(), || {}))
        .unwrap()
        .unwrap();
    owner
        .start_loopback(
            bootstrap(),
            transport,
            MeetingCookies::new(cookies, endpoint),
        )
        .unwrap();

    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let current = successful(receive(read(&owner, None)).await);
        let source = current["version"]
            .as_str()
            .unwrap()
            .split_once(':')
            .unwrap()
            .0;
        let _admission = submit_control(
            &owner,
            "join",
            "joinMeetingCall",
            json!({"sourceID":source,"callID":CALL,"url":LINK}),
            context("session"),
        );
        let work = next(&owner).await;
        let ticket = &work["ticket"];
        let denied = Some(EndpointError::Refused(Failure::NotAuthorized));
        let primary = registration("main", false, true);
        let presenter = registration("presentation", true, false);
        let join = target("join", MAIN);
        assert_eq!(
            transition(&owner, ticket, REGISTER, TOKEN, primary.clone())
                .await
                .err(),
            denied
        );
        assert_eq!(
            transition(&owner, ticket, UPDATE, TOKEN, join.clone())
                .await
                .err(),
            denied
        );
        signal(&owner, ticket, "device", MEDIA, MEDIA_OFFER)
            .await
            .unwrap();
        transition(&owner, ticket, REGISTER, TOKEN, primary.clone())
            .await
            .unwrap();
        assert_eq!(
            transition(&owner, ticket, REGISTER, TOKEN, primary)
                .await
                .err(),
            denied
        );
        assert_eq!(
            transition(&owner, ticket, UPDATE, TOKEN, target("join", FOREIGN))
                .await
                .err(),
            denied
        );
        assert_eq!(
            signal(&owner, ticket, "device", UPDATE, &raw_state(MAIN, 1))
                .await
                .err(),
            denied
        );
        transition(&owner, ticket, UPDATE, TOKEN, join.clone())
            .await
            .unwrap();
        assert_eq!(
            transition(&owner, ticket, UPDATE, TOKEN, join.clone())
                .await
                .err(),
            denied
        );
        signal(&owner, ticket, "device", UPDATE, &acknowledgement())
            .await
            .unwrap();
        transition(&owner, ticket, UPDATE, TOKEN, join.clone())
            .await
            .unwrap();
        assert_eq!(
            transition(&owner, ticket, UPDATE, TOKEN, join).await.err(),
            denied
        );

        let selectors = sync_request();
        let space = string_field(1, SPACE);
        for _ in 0..2 {
            signal(&owner, ticket, "device", SYNC, &selectors)
                .await
                .unwrap();
            assert_eq!(
                signal(&owner, ticket, "device", SECONDARY, &space)
                    .await
                    .err(),
                denied
            );
        }
        signal(&owner, ticket, "device", SYNC, &selectors)
            .await
            .unwrap();
        exercise_moderation(&owner, ticket, &selectors).await;
        activities::exercise(&owner, ticket).await;
        signal(&owner, ticket, "device", SECONDARY, &space)
            .await
            .unwrap();
        signal(&owner, ticket, "device", MEDIA, MEDIA_OFFER)
            .await
            .unwrap();
        assert_eq!(
            transition(&owner, ticket, REGISTER, TOKEN, presenter.clone())
                .await
                .err(),
            denied
        );
        transition(&owner, ticket, REGISTER, CHILD_TOKEN, presenter)
            .await
            .unwrap();
        let join_child = target("join", DISPLAY);
        let joining = transition(&owner, ticket, UPDATE, CHILD_TOKEN, join_child);
        tokio::pin!(joining);
        tokio::select! {
            result = &mut joining => panic!("join completed while held: {:?}", result.err()),
            _ = update_started => {}
        }
        let stop = control(&owner, source, CALL, "hangUp", None, "session");
        assert_eq!(next(&owner).await["kind"], "stop");
        assert_eq!(
            transition(&owner, ticket, UPDATE, TOKEN, target("leave", FOREIGN))
                .await
                .err(),
            denied
        );
        resume.send(()).unwrap();
        joining.await.unwrap();
        let leave_child = target("leave", DISPLAY);
        transition(&owner, ticket, UPDATE, CHILD_TOKEN, leave_child.clone())
            .await
            .unwrap();
        assert_eq!(
            transition(&owner, ticket, UPDATE, CHILD_TOKEN, leave_child)
                .await
                .err(),
            denied
        );
        transition(&owner, ticket, UPDATE, TOKEN, target("leave", MAIN))
            .await
            .unwrap();
        report(
            &owner,
            json!({"ticket":ticket,"kind":"closed","failed":false}),
        );
        assert_eq!(
            successful(receive(stop).await)["meetingCall"]["phase"],
            "ended"
        );
    })
    .await
    .unwrap();

    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || {
        server.join().unwrap();
        meet.join().unwrap();
    })
    .await
    .unwrap();
}

async fn exercise_moderation(owner: &EmbeddedHost, ticket: &Value, selectors: &[u8]) {
    let denied = Some(EndpointError::Refused(Failure::NotAuthorized));
    let pin = moderate("pin", &[PEER], Some(true), false);
    let waiting = moderate("respondToWaiting", &[GUEST, OTHER_GUEST], Some(true), true);
    assert_eq!(
        transition(owner, ticket, UPDATE, TOKEN, pin.clone())
            .await
            .err(),
        denied
    );
    signal(owner, ticket, "device", SYNC, selectors)
        .await
        .unwrap();
    assert_eq!(
        signal(owner, ticket, "device", UPDATE, &raw_state(GUEST, 1))
            .await
            .err(),
        denied
    );
    for forged in [
        moderate("pin", &[FOREIGN], Some(true), false),
        moderate("remove", &[MAIN], None, false),
        moderate("mute", &[GUEST], None, false),
    ] {
        assert_eq!(
            transition(owner, ticket, UPDATE, TOKEN, forged).await.err(),
            denied
        );
    }
    for forged in [
        moderate("respondToWaiting", &[GUEST, GUEST], Some(true), true),
        moderate("respondToWaiting", &[GUEST, PEER], Some(true), true),
    ] {
        assert_eq!(
            transition(owner, ticket, BULK, TOKEN, forged).await.err(),
            denied
        );
    }
    transition(owner, ticket, UPDATE, TOKEN, pin.clone())
        .await
        .unwrap();
    let confirmed = transition(owner, ticket, BULK, TOKEN, waiting.clone())
        .await
        .unwrap();
    assert_eq!(
        confirmed.body,
        STANDARD.encode(partial_bulk_receipt()).into_bytes()
    );
    assert!(
        transition(owner, ticket, BULK, TOKEN, waiting)
            .await
            .is_err()
    );
    signal(owner, ticket, "device", SYNC, selectors)
        .await
        .unwrap();
    signal(owner, ticket, "device", SYNC, selectors)
        .await
        .unwrap();
    assert_eq!(
        transition(owner, ticket, UPDATE, TOKEN, pin).await.err(),
        denied
    );
}

fn moderate(action: &str, targets: &[&str], enabled: Option<bool>, bulk: bool) -> Value {
    json!({"kind":"moderate","command":{"action":action,"targets":targets,"enabled":enabled,"bulk":bulk}})
}

pub(super) async fn transition(
    owner: &EmbeddedHost,
    ticket: &Value,
    method: &str,
    token: &str,
    intent: Value,
) -> Result<BinaryReply, EndpointError> {
    send_signal(
        owner,
        ticket,
        "device",
        json!({"method":method,"deviceExtension":method.starts_with("MeetingDeviceService/"),
        "token":token,"timeoutMilliseconds":5000,"transition":intent}),
        &[],
    )
    .await
}

pub(super) fn registration(media: &str, presentation: bool, waiting: bool) -> Value {
    json!({"kind":"register","mediaSession":format!("mediasessions/{media}"),
        "presentation":presentation,"supportsWaitingRoom":waiting})
}

fn target(kind: &str, device: &str) -> Value {
    json!({"kind":kind,"device":device})
}

fn meet_fixture(meet: &TcpListener, pending: oneshot::Sender<()>, resume: mpsc::Receiver<()>) {
    let mut resolved = resolve_request(meet, CODE);
    reply(
        resolved.get_mut(),
        space(CODE, LINK).as_bytes(),
        "X-Goog-Meeting-Token: resolve-token\r\n",
    );
    media_response(meet, "main");
    let register = register_body("main", true, None);
    respond_meet(
        meet,
        REGISTER,
        &register,
        TOKEN,
        &device_body(MAIN, 2, 3, 1, None),
        "",
    );
    respond_meet(
        meet,
        UPDATE,
        &join_body(MAIN, "main", 1, true),
        TOKEN,
        &device_body(MAIN, 9, 3, 1, None),
        "",
    );
    respond_meet(
        meet,
        UPDATE,
        &acknowledgement(),
        TOKEN,
        &device_body(MAIN, 9, 3, 1, None),
        "",
    );
    respond_meet(
        meet,
        UPDATE,
        &join_body(MAIN, "main", 1, true),
        TOKEN,
        &device_body(MAIN, 13, 0, 1, None),
        "ETag: 41-waiting\r\n",
    );
    for (revision, participant) in [
        (40, MAIN),
        (42, "spaces/fictional/devices/other"),
        (43, MAIN),
    ] {
        respond_meet(
            meet,
            SYNC,
            &sync_request(),
            TOKEN,
            &collections(revision, &device_body(participant, 1, 0, 1, None)),
            "",
        );
    }
    moderation_fixture(meet);
    activities::fixture(meet);
    respond_meet(
        meet,
        SECONDARY,
        &string_field(1, SPACE),
        TOKEN,
        &string_field(1, CHILD_TOKEN),
        "",
    );
    media_response(meet, "presentation");
    respond_meet(
        meet,
        REGISTER,
        &register_body("presentation", false, None),
        CHILD_TOKEN,
        &device_body(DISPLAY, 2, 0, 1, Some(MAIN)),
        "",
    );
    let mut child = meet_request(
        meet,
        UPDATE,
        &join_body(DISPLAY, "presentation", 2, false),
        None,
        Some(CHILD_TOKEN),
    );
    pending.send(()).unwrap();
    resume.recv_timeout(Duration::from_secs(5)).unwrap();
    reply(
        child.get_mut(),
        STANDARD
            .encode(device_body(DISPLAY, 1, 0, 2, Some(MAIN)))
            .as_bytes(),
        "",
    );
    respond_meet(
        meet,
        UPDATE,
        &raw_state(DISPLAY, 6),
        CHILD_TOKEN,
        &device_body(DISPLAY, 6, 0, 0, None),
        "",
    );
    respond_meet(
        meet,
        UPDATE,
        &raw_state(MAIN, 6),
        TOKEN,
        &device_body(MAIN, 6, 0, 1, None),
        "",
    );
}

fn moderation_fixture(meet: &TcpListener) {
    let mut organizer = device_body(MAIN, 1, 0, 1, None);
    number(&mut organizer, 46, 1);
    part(&mut organizer, 13, &[1, 82]);
    let peer = device_body(PEER, 1, 0, 1, None);
    let guest = device_body(GUEST, 3, 0, 1, None);
    let other = device_body(OTHER_GUEST, 13, 0, 1, None);
    let roster = [organizer.as_slice(), &peer, &guest, &other];
    let selectors = sync_request();
    respond_meet(
        meet,
        SYNC,
        &selectors,
        TOKEN,
        &roster_collection(44, &roster),
        "",
    );

    let mut pinned = string_field(1, PEER);
    part(&mut pinned, 52, b"\x08\x01");
    let pin = update(&pinned, &string_field(1, "spotlight_info"));
    respond_meet(meet, UPDATE, &pin, TOKEN, &peer, "");

    let mut waiting = string_field(1, SPACE);
    part(&mut waiting, 2, GUEST.as_bytes());
    part(&mut waiting, 2, OTHER_GUEST.as_bytes());
    part(&mut waiting, 3, b"\x20\x01");
    part(&mut waiting, 4, b"\x0a\x0ajoin_state");
    respond_meet(meet, BULK, &waiting, TOKEN, &partial_bulk_receipt(), "");
    let mut duplicate = partial_bulk_receipt();
    duplicate.extend(partial_bulk_receipt());
    respond_meet(meet, BULK, &waiting, TOKEN, &duplicate, "");

    // A demotion from a newer FULL snapshot cannot be undone by a late reply.
    let demoted = device_body(MAIN, 1, 0, 1, None);
    respond_meet(
        meet,
        SYNC,
        &selectors,
        TOKEN,
        &roster_collection(45, &[&demoted, &peer]),
        "",
    );
    respond_meet(
        meet,
        SYNC,
        &selectors,
        TOKEN,
        &roster_collection(44, &roster),
        "",
    );
}

fn partial_bulk_receipt() -> Vec<u8> {
    let mut confirmed = string_field(1, GUEST);
    part(&mut confirmed, 3, &device_body(GUEST, 1, 0, 1, None));
    let mut rejected = string_field(1, OTHER_GUEST);
    part(&mut rejected, 2, b"\x08\x07");
    let mut reply = Vec::new();
    part(&mut reply, 1, &confirmed);
    part(&mut reply, 1, &rejected);
    reply
}

pub(super) fn media_response(meet: &TcpListener, id: &str) {
    let mut media = meet_request(meet, MEDIA, MEDIA_OFFER, None, None);
    let mut body = string_field(1, &format!("mediasessions/{id}"));
    part(&mut body, 2, b"\x08\x01");
    reply(media.get_mut(), STANDARD.encode(&body).as_bytes(), "");
}

pub(super) const fn media_offer() -> &'static [u8] {
    MEDIA_OFFER
}

pub(super) fn respond_meet(
    meet: &TcpListener,
    method: &str,
    request: &[u8],
    token: &str,
    response: &[u8],
    extra: &str,
) {
    let mut socket = meet_request(meet, method, request, None, Some(token));
    reply(
        socket.get_mut(),
        STANDARD.encode(response).as_bytes(),
        extra,
    );
}

pub(super) fn device_body(
    name: &str,
    state: u64,
    transfer: u64,
    capture: u64,
    primary: Option<&str>,
) -> Vec<u8> {
    let mut body = string_field(1, name);
    number(&mut body, 4, state);
    number(&mut body, 54, transfer);
    number(&mut body, 25, capture);
    if let Some(primary) = primary {
        part(&mut body, 21, primary.as_bytes());
    }
    body
}

pub(super) fn register_body(media: &str, waiting: bool, receiver: Option<(&str, &str)>) -> Vec<u8> {
    let mut row = Vec::new();
    number(&mut row, 4, 2);
    part(&mut row, 22, media.as_bytes());
    number(&mut row, 25, 1);
    number(&mut row, 38, 1);
    if waiting {
        part(&mut row, 39, &[22]);
    }
    let mut body = string_field(1, SPACE);
    part(&mut body, 2, &row);
    if let Some((id, client)) = receiver {
        part(&mut body, 4, id.as_bytes());
        part(&mut body, 5, client.as_bytes());
    }
    body
}

fn join_body(name: &str, media: &str, capture: u64, transfer: bool) -> Vec<u8> {
    let mut row = string_field(1, name);
    number(&mut row, 4, 1);
    part(&mut row, 22, media.as_bytes());
    number(&mut row, 25, capture);
    number(&mut row, 38, 1);
    let mut mask = Vec::new();
    for path in [
        "cloud_session_id",
        "join_state",
        "media_capture_type",
        "participation_mode",
    ] {
        part(&mut mask, 1, path.as_bytes());
    }
    if transfer {
        part(&mut mask, 1, b"transfer");
    }
    update(&row, &mask)
}

pub(super) fn raw_state(name: &str, state: u64) -> Vec<u8> {
    let mut row = string_field(1, name);
    number(&mut row, 4, state);
    update(&row, b"\x0a\x0ajoin_state")
}

fn acknowledgement() -> Vec<u8> {
    let mut row = string_field(1, MAIN);
    part(&mut row, 41, b"\x08\x01\x10\x02");
    let mut body = Vec::new();
    part(&mut body, 1, &row);
    body
}

fn update(row: &[u8], mask: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    part(&mut body, 1, row);
    part(&mut body, 2, mask);
    body
}

fn sync_request() -> Vec<u8> {
    let mut body = string_field(1, SPACE);
    part(&mut body, 3, b"");
    body
}

fn collections(version: u64, device: &[u8]) -> Vec<u8> {
    roster_collection(version, &[device])
}

fn roster_collection(version: u64, devices: &[&[u8]]) -> Vec<u8> {
    full_collection(2, version, devices)
}

fn full_collection(tag: u32, version: u64, rows: &[&[u8]]) -> Vec<u8> {
    let mut metadata = Vec::new();
    number(&mut metadata, 1, version);
    let mut full = Vec::new();
    part(&mut full, 1, &metadata);
    for row in rows {
        part(&mut full, 2, row);
    }
    let mut branch = Vec::new();
    part(&mut branch, 2, &full);
    let mut response = Vec::new();
    part(&mut response, tag, &branch);
    response
}

fn string_field(tag: u32, value: &str) -> Vec<u8> {
    let mut body = Vec::new();
    part(&mut body, tag, value.as_bytes());
    body
}
