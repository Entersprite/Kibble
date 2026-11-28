use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const CODE: &str = "abc-defg-hij";
const LINK: &str = "https://meet.google.com/abc-defg-hij";
const KEY: &str = "AIzaAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const CREATE_ID: &str = "00000000-0000-4000-8000-000000000001";
const LOST_ID: &str = "00000000-0000-4000-8000-000000000002";

#[tokio::test]
async fn meeting_links_are_bound_to_the_device_and_never_repeat_a_creation() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, transport) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let meet_address = listener.local_addr().unwrap();
    let transport =
        transport.with_meet_endpoint(Url::parse(&format!("http://{meet_address}")).unwrap());
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let cookies = MeetingCookies::new(cookies, meet_address);
    let primary = thread::spawn(move || {
        let mut poll = boot(&chat, false, &[world_item("one", 30, false)]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let (issued, creation_started) = oneshot::channel();
    let (complete, complete_creation) = mpsc::channel();
    let provider = thread::spawn(move || {
        shell(&listener);
        let mut create = request(
            &listener,
            "MeetingSpaceService/CreateMeetingSpace",
            &[64, 1],
            None,
            None,
        );
        issued.send(()).unwrap();
        complete_creation
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        reply(create.get_mut(), space(CODE, LINK).as_bytes(), "");

        shell(&listener);
        let lost = request(
            &listener,
            "MeetingSpaceService/CreateMeetingSpace",
            &[64, 1],
            None,
            None,
        );
        drop(lost);

        for link in [LINK, "https://meet.google.com/xyz-lmno-pqr"] {
            let mut resolve = resolve_request(&listener, CODE);
            reply(
                resolve.get_mut(),
                space(CODE, LINK).as_bytes(),
                "X-Goog-Meeting-Token: fixture-token\r\n",
            );
            let mut agenda = request(
                &listener,
                "MeetingCalendarAgendaService/FetchCalendarEvent",
                &[],
                None,
                Some("fixture-token"),
            );
            let mut event = Vec::new();
            part(&mut event, 5, b"  Weekly check-in  ");
            part(&mut event, 17, link.as_bytes());
            let mut result = Vec::new();
            part(&mut result, 1, &event);
            reply(agenda.get_mut(), STANDARD.encode(result).as_bytes(), "");
        }
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(15), async {
        ready(&owner).await;
        let state = successful(receive(read(&owner, None, 0)).await);
        assert_eq!(state["supportsMeetingLinkCreation"], true);
        assert_eq!(state["supportsMeetingLinkPreview"], true);
        assert_ne!(state["supportsMeetingLinks"], true);
        let version = state["version"].as_str().unwrap();
        let (source, _) = version.split_once(':').unwrap();
        assert_eq!(
            successful(receive(read(&owner, Some(version), 20)).await),
            state
        );

        let mut foreign = context("other");
        foreign.device = "other-device".into();
        assert_failure(
            receive(submit_control(
                &owner,
                "foreign",
                "createMeetingLink",
                json!({"sourceID":source,"requestID":CREATE_ID}),
                foreign,
            ))
            .await,
            "staleCallSource",
        );
        assert_failure(
            receive(preview(
                &owner,
                source,
                "https://meet.google.com/malformed/../abc-defg-hij",
            ))
            .await,
            "invalidRequest",
        );

        let pending = create(&owner, source, CREATE_ID);
        creation_started.await.unwrap();
        assert_failure(
            receive(create(&owner, source, CREATE_ID)).await,
            "operationConflict",
        );
        assert_failure(receive(create(&owner, source, LOST_ID)).await, "deviceBusy");
        complete.send(()).unwrap();
        assert_eq!(successful(receive(pending).await), LINK);
        assert_failure(
            receive(create(&owner, source, LOST_ID)).await,
            "providerFailure",
        );
        assert_failure(
            receive(create(&owner, source, LOST_ID)).await,
            "operationConflict",
        );

        let url = "https://meet.google.com/meet/abc-defg-hij/?authuser=99&token=discarded";
        assert_eq!(
            successful(receive(preview(&owner, source, url)).await),
            "Weekly check-in"
        );
        assert!(successful(receive(preview(&owner, source, LINK)).await).is_null());

        let wait = read(&owner, Some(version), 20_000);
        assert_eq!(successful(receive(read(&owner, None, 0)).await), state);
        owner.stop_google("cache".into()).unwrap();
        assert_failure(receive(wait).await, "staleCallSource");
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || {
        primary.join().unwrap();
        provider.join().unwrap()
    })
    .await
    .unwrap();
}

fn read(owner: &EmbeddedHost, after: Option<&str>, wait: u64) -> PendingRequest {
    submit_control(
        owner,
        "state",
        "readCallState",
        json!({"after":after,"waitMilliseconds":wait}),
        context("session"),
    )
}

fn create(owner: &EmbeddedHost, source: &str, id: &str) -> PendingRequest {
    submit_control(
        owner,
        "create",
        "createMeetingLink",
        json!({"sourceID":source,"requestID":id}),
        context("session"),
    )
}

fn preview(owner: &EmbeddedHost, source: &str, url: &str) -> PendingRequest {
    submit_control(
        owner,
        "preview",
        "previewMeetingLink",
        json!({"sourceID":source,"url":url}),
        context("session"),
    )
}

pub(super) fn resolve_request(listener: &TcpListener, code: &str) -> BufReader<TcpStream> {
    shell(listener);
    let mut body = Vec::new();
    part(&mut body, 1, code.as_bytes());
    let mut identifier = vec![8, 2];
    part(&mut identifier, 2, code.as_bytes());
    request(
        listener,
        "MeetingSpaceService/ResolveMeetingSpace",
        &body,
        Some(&STANDARD.encode(identifier)),
        None,
    )
}

pub(super) fn shell(listener: &TcpListener) {
    let (mut socket, request) = accept(listener);
    assert_eq!(request.method, "GET");
    assert!(
        request
            .target
            .starts_with("/call?authuser=2&hl=en&mc=CgA%3D&origin=")
    );
    assert!(request.optional_header("authorization").is_none());
    reply(
        socket.get_mut(),
        format!(r#"WIZ_global_data = {{"JyGAEc":"tag[0,1,2,null,3]","key":"{KEY}/{KEY}","stream":[ "hc:cc",7,null,null,null,null,"fixture-client" ]}}"#)
            .as_bytes(),
        "",
    );
}

pub(super) fn request(
    listener: &TcpListener,
    operation: &str,
    body: &[u8],
    identifier: Option<&str>,
    token: Option<&str>,
) -> BufReader<TcpStream> {
    let (mut socket, request) = accept(listener);
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        format!("/$rpc/google.rtc.meetings.v1.{operation}")
    );
    assert_eq!(request.header("origin"), "https://meet.google.com");
    assert!(
        request
            .header("referer")
            .starts_with("https://meet.google.com/call?authuser=2&")
    );
    assert_eq!(request.header("x-goog-api-key"), KEY);
    assert_eq!(request.header("x-goog-authuser"), "2");
    assert_eq!(
        request.header("x-goog-meeting-rtcclient"),
        STANDARD.encode([8, 0, 16, 1, 24, 2, 40, 3])
    );
    assert!(
        request
            .header("x-goog-meeting-debugid")
            .starts_with("dbg_web_")
    );
    assert!(request.header("authorization").contains(" SAPISID3PHASH "));
    assert!(request.header("authorization").contains(" SAPISID1PHASH "));
    assert_eq!(
        request.optional_header("x-goog-meeting-identifier"),
        identifier
    );
    assert_eq!(request.optional_header("x-goog-meeting-token"), token);
    assert_eq!(
        request.header("content-length").parse::<usize>().unwrap(),
        body.len()
    );
    let mut actual = vec![0; body.len()];
    socket.read_exact(&mut actual).unwrap();
    assert_eq!(actual, body);
    socket
}

pub(super) fn space(code: &str, link: &str) -> String {
    let mut output = Vec::new();
    part(&mut output, 1, b"spaces/fictional");
    part(&mut output, 2, code.as_bytes());
    part(&mut output, 3, link.as_bytes());
    STANDARD.encode(output)
}

pub(super) struct MeetingCookies {
    chat: Cookies,
    endpoint: std::net::SocketAddr,
    rotated: bool,
}

impl MeetingCookies {
    pub(super) fn new(chat: Cookies, endpoint: std::net::SocketAddr) -> Self {
        Self {
            chat,
            endpoint,
            rotated: false,
        }
    }
}

impl CookieStore for MeetingCookies {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable> {
        if url.port() == Some(self.endpoint.port()) {
            assert!(url.query().is_none());
            let sapisid = if self.rotated {
                "rotated-meet"
            } else {
                "fixture"
            };
            return Ok(Some(format!(
                "SAPISID={sapisid}; __Secure-1PAPISID=first; __Secure-3PAPISID=third"
            )));
        }
        self.chat.cookie_header(url)
    }

    fn absorb(&mut self, url: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        if url.port() == Some(self.endpoint.port()) {
            assert!(url.query().is_none());
            self.rotated |= fields
                .iter()
                .any(|field| field.as_bytes() == b"SAPISID=rotated-meet; Path=/");
            return Ok(());
        }
        self.chat.absorb(url, fields)
    }
}
