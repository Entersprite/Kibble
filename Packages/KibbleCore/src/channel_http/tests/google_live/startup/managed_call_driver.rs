use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_meeting_links::{MeetingCookies, resolve_request, space},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service::Failure;
use crate::service_wire::host::{
    BinaryReply, EndpointError,
    call_driver::Device,
    runtime::{EmbeddedHost, PendingRequest},
};

const FIRST: &str = "c9cee47a-a53f-4328-9a62-f0cfc15173cc";
const SECOND: &str = "d2883098-6863-484b-936b-fd92f823f708";
const THIRD: &str = "eda70708-7a64-4589-b21a-5c7231e47243";
const MISMATCH: &str = "41ae1a2e-7271-4897-9786-48a394e90670";
const CANCELLED_EARLY: &str = "53380a0d-4757-4cb8-88f3-9258dd96ab6c";
const CODE: &str = "abc-defg-hij";
const LINK: &str = "https://meet.google.com/abc-defg-hij";
const MEDIA: &str = "MediaSessionService/CreateMediaSession";
const REGISTER: &str = "MeetingDeviceService/CreateMeetingDevice";
const ROLE: &str = "MeetingDeviceService/ChangeMeetingRole";
const READ: &str = "MeetingDeviceService/CreateTokenForSecondary";
const READ_POLICY: &str = "MeetingUserService/GetUser";
const UPDATE: &str = "MeetingDeviceService/UpdateMeetingDevice";
const MEDIA_BODY: &[u8] = b"\x0a\x05\x1a\x03\x0a\x01\x01";
const DEVICE_BODY: &[u8] = &[10, 1, 255];
const LEAVE_BODY: &[u8] =
    b"\x0a\x19\x0a\x15spaces/demo/devices/a\x20\x06\x12\x0c\x0a\x0ajoin_state";

#[tokio::test]
async fn rust_meeting_lease_owns_admission_progress_and_drained_teardown() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    owner
        .control(|host| host.register_call_driver(device(), || {}))
        .unwrap()
        .unwrap();
    let (listener, transport) = fixture();
    let meet = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = meet.local_addr().unwrap();
    let transport =
        transport.with_meet_endpoint(Url::parse(&format!("http://{endpoint}")).unwrap());
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let (delayed_started, delayed) = oneshot::channel();
    let meet = thread::spawn(move || {
        let mut mismatched = resolve_request(&meet, CODE);
        reply(
            mismatched.get_mut(),
            space("xyz-lmno-pqr", "https://meet.google.com/xyz-lmno-pqr").as_bytes(),
            "X-Goog-Meeting-Token: other-meeting\r\n",
        );
        let mut blocked = resolve_request(&meet, CODE);
        delayed_started.send(()).unwrap();
        assert_eq!(blocked.read(&mut [0]).unwrap(), 0);
        for round in 0..3 {
            let mut socket = resolve_request(&meet, CODE);
            reply(
                socket.get_mut(),
                space(CODE, LINK).as_bytes(),
                "X-Goog-Meeting-Token: driver-fixture-token\r\n",
            );
            if round == 0 {
                signal_fixture(&meet);
            }
        }
    });
    let provider = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(
            bootstrap(),
            transport,
            MeetingCookies::new(cookies, endpoint),
        )
        .unwrap();

    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let initial = successful(receive(read(&owner, None)).await);
        assert_eq!(initial["supportsMeetingLinks"], true);
        let version = initial["version"].as_str().unwrap();
        let source = version.split_once(':').unwrap().0;
        assert_failure(receive(join(&owner, source, MISMATCH)).await, "providerFailure");
        assert!(owner.control(|host| host.next_call_work(&device())).unwrap().unwrap().is_none());
        assert_failure(receive(join(&owner, source, MISMATCH)).await, "operationConflict");

        let abandoned = join(&owner, source, CANCELLED_EARLY);
        delayed.await.unwrap();
        drop(abandoned);
        let cleanup = next(&owner).await;
        assert_eq!(cleanup["kind"], "stop");
        report(&owner, json!({"ticket":cleanup["ticket"],"kind":"closed","failed":false}));

        let current = successful(receive(read(&owner, None)).await);
        let version = current["version"].as_str().unwrap();
        let watched = read(&owner, Some(version));

        let pending = join(&owner, source, FIRST);
        let work = next(&owner).await;
        assert_eq!(work["url"], LINK);
        assert_eq!(work["kind"], "join");
        assert_eq!(work["account"], "cache");
        assert_eq!(work["revision"], "initial:cache");
        assert_eq!(work["selfID"], "self");
        assert_eq!(work["callID"], FIRST);
        assert_eq!(work["media"], json!({"microphoneMuted":true,"cameraEnabled":false}));
        assert_eq!(work["resolution"]["accountIndex"], 2);
        assert_eq!(work["resolution"]["streamApplication"], 7);
        assert_eq!(work["resolution"]["streamClientVersion"], "fixture-client");
        assert_eq!(work["resolution"]["spaceResponse"], space(CODE, LINK));
        assert_eq!(work["resolution"]["token"], "driver-fixture-token");
        assert_eq!(
            signal(&owner, &work["ticket"], "foreign", MEDIA, MEDIA_BODY).await.err(),
            Some(EndpointError::Refused(Failure::NotAuthorized)),
        );
        assert_eq!(
            signal(&owner, &work["ticket"], "device", "MeetingDeviceService/../CreateMeetingDevice", DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::UnsupportedOperation)),
        );
        assert_eq!(
            signal(&owner, &work["ticket"], "device", MEDIA, DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::NotAuthorized)),
        );
        let media = signal(&owner, &work["ticket"], "device", MEDIA, MEDIA_BODY).await.unwrap();
        let header: Value = serde_json::from_slice(&media.header).unwrap();
        assert_eq!(header["status"], 200);
        assert_eq!(header["token"], "device-fixture-token");
        assert_eq!(header["debugId"], "fixture-conference");
        assert_eq!(header["etag"], "fixture-etag");
        assert_eq!(media.body, [0, 255, 9]);
        assert_eq!(signal(&owner, &work["ticket"], "device", REGISTER, DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::UnsupportedOperation)));
        assert_eq!(signal(&owner, &work["ticket"], "device", ROLE, DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::NotAuthorized)));
        assert_eq!(signal(&owner, &work["ticket"], "device", READ, DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::NotAuthorized)));
        let refused = signal(&owner, &work["ticket"], "device", READ_POLICY, DEVICE_BODY).await.unwrap();
        let header: Value = serde_json::from_slice(&refused.header).unwrap();
        assert_eq!(header["status"], 403);
        assert_eq!(refused.body, b"fixed fixture refusal");
        let connecting = successful(receive(watched).await);
        assert!(!format!("{connecting}").contains("fixture-token"));
        assert!(connecting.get("resolution").is_none());
        assert_eq!(connecting["meetingCall"]["target"]["meetingURL"], LINK);
        assert_eq!(connecting["meetingCall"]["phase"], "connecting");
        assert_eq!(connecting["meetingCall"]["isMuted"], true);
        assert_failure(receive(join(&owner, source, FIRST)).await, "operationConflict");
        assert_failure(receive(join(&owner, source, SECOND)).await, "deviceBusy");
        assert_failure(receive(control(&owner, source, FIRST, "hangUp", None, "unrelated")).await, "notAuthorized");

        report(&owner, json!({"ticket":work["ticket"],"kind":"progress","phase":"connecting",
            "admission":"waitingRoom","muted":true}));
        report(&owner, json!({"ticket":work["ticket"],"kind":"outcome","command":work["command"],"accepted":true}));
        let admitted = successful(receive(pending).await);
        assert_eq!(admitted["meetingCall"]["admission"], "waitingRoom");
        assert!(!format!("{admitted}").contains("fixture-token"));
        report(&owner, json!({"ticket":work["ticket"],"kind":"progress","phase":"connected",
            "muted":true,"title":"Confirmed title"}));
        let mute = control(&owner, source, FIRST, "mute", Some(false), "session");
        let mute_work = next(&owner).await;
        assert_eq!(mute_work["ticket"], work["ticket"]);
        assert_eq!(mute_work["kind"], "mute");
        assert_eq!(mute_work["muted"], false);
        report(&owner, json!({"ticket":work["ticket"],"kind":"progress","phase":"connected","muted":false}));
        report(&owner, json!({"ticket":work["ticket"],"kind":"outcome","command":mute_work["command"],"accepted":true}));
        let muted = successful(receive(mute).await);
        assert_eq!(muted["meetingCall"]["target"]["displayName"], "Confirmed title");
        assert_eq!(muted["meetingCall"]["isMuted"], false);

        let hang_up = control(&owner, source, FIRST, "hangUp", None, "session");
        assert_eq!(next(&owner).await["kind"], "stop");
        assert_failure(receive(join(&owner, source, SECOND)).await, "deviceBusy");
        assert_eq!(
            signal(&owner, &work["ticket"], "device", UPDATE, DEVICE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::AccountDisabled)),
        );
        assert_eq!(signal(&owner, &work["ticket"], "device", UPDATE, LEAVE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::AccountDisabled)));
        report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
        assert_eq!(successful(receive(hang_up).await)["meetingCall"]["phase"], "ended");
        assert_eq!(
            signal(&owner, &work["ticket"], "device", UPDATE, LEAVE_BODY).await.err(),
            Some(EndpointError::Refused(Failure::NotAuthorized)),
        );

        let cancelled = join(&owner, source, SECOND);
        let work = next(&owner).await;
        drop(cancelled);
        let cleanup = next(&owner).await;
        assert_eq!(cleanup["kind"], "stop");
        assert_eq!(cleanup["ticket"], work["ticket"]);
        assert_failure(receive(join(&owner, source, THIRD)).await, "deviceBusy");
        report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
        assert_failure(receive(join(&owner, source, SECOND)).await, "operationConflict");

        let retired = join(&owner, source, THIRD);
        let work = next(&owner).await;
        owner.stop_google("cache".into()).unwrap();
        assert_failure(receive(retired).await, "accountDisabled");
        assert_eq!(next(&owner).await["ticket"], work["ticket"]);
        report(&owner, json!({"ticket":work["ticket"],"kind":"closed","failed":false}));
    }).await.unwrap();

    tokio::task::spawn_blocking(move || {
        meet.join().unwrap();
        provider.join().unwrap();
    })
    .await
    .unwrap();
}

pub(super) async fn signal(
    owner: &EmbeddedHost,
    ticket: &Value,
    device: &str,
    method: &str,
    body: &[u8],
) -> Result<BinaryReply, EndpointError> {
    let device_rpc = method.starts_with("MeetingDeviceService/");
    send_signal(
        owner,
        ticket,
        device,
        json!({"method":method,"deviceExtension":device_rpc,
        "token":(method != MEDIA).then_some("device-fixture-token"),"timeoutMilliseconds":1500}),
        body,
    )
    .await
}

pub(super) async fn send_signal(
    owner: &EmbeddedHost,
    ticket: &Value,
    device: &str,
    request: Value,
    body: &[u8],
) -> Result<BinaryReply, EndpointError> {
    let input = serde_json::from_value(json!({
        "device":{"principal":"owner","device":device},
        "ticket":ticket, "request":request
    }))
    .unwrap();
    let mut pending = owner.call_signaling(input, body.to_vec()).unwrap();
    loop {
        if let Some(reply) = pending.try_next().unwrap() {
            return reply;
        }
        time::sleep(Duration::from_millis(1)).await;
    }
}

fn signal_fixture(listener: &TcpListener) {
    let (mut socket, request) = expect_signal(listener, MEDIA, MEDIA_BODY);
    assert!(request.optional_header("x-goog-meeting-token").is_none());
    assert!(
        request
            .optional_header("x-goog-ext-174067345-bin")
            .is_none()
    );
    reply(
        socket.get_mut(),
        &[0, 255, 9],
        concat!(
            "Set-Cookie: SAPISID=rotated-meet; Path=/\r\n",
            "X-Goog-Meeting-Token: device-fixture-token\r\n",
            "X-Goog-Meeting-Debugid: fixture-conference\r\n",
            "ETag: fixture-etag\r\n"
        ),
    );

    let (mut socket, request) = expect_signal(listener, READ_POLICY, DEVICE_BODY);
    assert_eq!(
        request.header("x-goog-meeting-token"),
        "device-fixture-token"
    );
    assert!(
        request
            .optional_header("x-goog-ext-174067345-bin")
            .is_none()
    );
    assert!(
        request
            .header("cookie")
            .starts_with("SAPISID=rotated-meet;")
    );
    socket.get_mut().write_all(
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 21\r\nConnection: close\r\n\r\nfixed fixture refusal"
    ).unwrap();
}

fn expect_signal(
    listener: &TcpListener,
    method: &str,
    body: &[u8],
) -> (BufReader<TcpStream>, Request) {
    let (mut socket, request) = accept(listener);
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        format!("/$rpc/google.rtc.meetings.v1.{method}")
    );
    assert_eq!(request.header("x-goog-authuser"), "2");
    assert_eq!(request.header("origin"), "https://meet.google.com");
    assert!(request.header("authorization").contains(" SAPISID3PHASH "));
    assert_eq!(
        request.header("content-length").parse::<usize>().unwrap(),
        body.len()
    );
    let mut actual = vec![0; body.len()];
    socket.read_exact(&mut actual).unwrap();
    assert_eq!(actual, body);
    (socket, request)
}

pub(super) fn device() -> Device {
    Device {
        principal: "owner".into(),
        device: "device".into(),
    }
}

pub(super) async fn next(owner: &EmbeddedHost) -> Value {
    loop {
        if let Some(work) = owner
            .control(|host| host.next_call_work(&device()))
            .unwrap()
            .unwrap()
        {
            return serde_json::to_value(work).unwrap();
        }
        time::sleep(Duration::from_millis(1)).await;
    }
}

pub(super) fn report(owner: &EmbeddedHost, frame: Value) {
    let report = serde_json::from_value(frame).unwrap();
    owner
        .control(move |host| host.report_call_work(&device(), report))
        .unwrap()
        .unwrap();
}

pub(super) fn read(owner: &EmbeddedHost, after: Option<&str>) -> PendingRequest {
    submit_control(
        owner,
        "read-call",
        "readCallState",
        json!({"after":after,"waitMilliseconds":1000}),
        context("session"),
    )
}

fn join(owner: &EmbeddedHost, source: &str, call: &str) -> PendingRequest {
    submit_control(
        owner,
        "join",
        "joinMeetingCall",
        json!({"sourceID":source,"callID":call,
        "url":"https://meet.google.com/meet/abc-defg-hij/?authuser=99",
        "media":{"microphoneMuted":true,"cameraEnabled":false}}),
        context("session"),
    )
}

pub(super) fn control(
    owner: &EmbeddedHost,
    source: &str,
    call: &str,
    action: &str,
    muted: Option<bool>,
    session: &str,
) -> PendingRequest {
    submit_control(
        owner,
        "control-call",
        "controlCall",
        json!({"sourceID":source,"callID":call,"action":action,"muted":muted}),
        context(session),
    )
}
