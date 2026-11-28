use super::{
    managed_batch::direct,
    managed_commands::{context, receive, successful},
    managed_directory::ready,
    managed_own_status::{boot, bootstrap},
    recovery::{number, part},
    *,
};
use crate::service_wire::{ReplyResult, host::runtime::EmbeddedHost};
use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

const PEOPLE_PATH: &str = "/$rpc/fixture-directory";
const COOKIE: &str = "SAPISID=directory-proof=; SCOPED=directory";
const MEMBER: &str = "123456789012345678901";

#[tokio::test]
async fn people_reuses_the_shell_lookup_and_auxiliary_auth_failure_preserves_the_chat_session() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    owner.enable_account_custody().unwrap();
    let (chat, people, transport, cookies) = setup();
    let chat_origin = format!("http://{}", chat.local_addr().unwrap());
    let (shell_requested, held) = oneshot::channel();
    let (release, answer) = mpsc::channel();
    let primary = thread::spawn(move || {
        let mut poll = boot(&chat, false, &[world_item("one", 30, false)]);
        let (mut shell, request) = accept(&chat);
        assert_eq!(request.target, "/u/2/app/home");
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.header("cookie"),
            "COMPASS=old; AUTH=registered; COMPASS=new"
        );
        shell_requested.send(()).unwrap();
        answer.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(shell.get_mut(),
            br#"<script>window.WIZ_global_data = ({"unused":"escaped \"} brace","Tzliq":"home-key"});</script>"#,
            "");
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let auxiliary = thread::spawn(move || {
        let mut first = request_people(&people, &chat_origin, "home-key", "oñe");
        let answer = json!([[
            [
                "one@example.invalid",
                null,
                "PERSON",
                [
                    MEMBER,
                    [],
                    [[null, "One Person"]],
                    [[null, "https://images.example/one.png"]]
                ]
            ],
            [
                "nameless@example.invalid",
                null,
                "PERSON",
                ["123456789012345678902", [], [], []]
            ],
            ["group@example.invalid", null, "GROUP", [MEMBER, [], [], []]],
            ["short@example.invalid", null, "PERSON", ["123", [], [], []]],
            ["", null, "PERSON", ["123456789012345678903", [], [], []]],
        ]]);
        reply(first.get_mut(), format!(")]}}'\n{answer}").as_bytes(), "");
        let mut second = request_people(&people, &chat_origin, "home-key", "denied");
        second
            .get_mut()
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut retry = request_people(&people, &chat_origin, "home-key", "retry");
        reply(retry.get_mut(), b"[[[]]]", "");
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    let state = time::timeout(Duration::from_secs(5), ready(&owner))
        .await
        .unwrap();
    assert_eq!(state["capabilities"]["canMentionNonMembers"], true);
    let abandoned = search(&owner, "abandoned", "never sent");
    time::timeout(Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    let current = search(&owner, "current", "oñe");
    drop(abandoned);
    release.send(()).unwrap();
    assert_eq!(
        successful(receive(current).await),
        json!([
            {"id":MEMBER,"kind":"human","displayName":"One Person","email":"one@example.invalid",
                "avatarURL":"https://images.example/one.png"},
            {"id":"123456789012345678902","kind":"human","email":"nameless@example.invalid"},
        ])
    );
    assert!(matches!(receive(search(&owner, "denied", "denied")).await,
        ReplyResult::Failure { code, details: Some(details) }
            if code == "providerFailure" && details["status"] == 401));
    assert_eq!(
        successful(receive(search(&owner, "retry", "retry")).await),
        json!([])
    );
    let after = time::timeout(Duration::from_secs(2), ready(&owner))
        .await
        .unwrap();
    assert_eq!(after["runtimeID"], state["runtimeID"]);
    assert!(owner.next_custody_work().unwrap().is_none());
    owner.stop_google("cache".into()).unwrap();
    primary.join().unwrap();
    auxiliary.join().unwrap();
}

#[tokio::test]
async fn bootstrap_key_and_addressed_membership_serve_the_mention_picker() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (chat, people, transport, cookies) = setup();
    let chat_origin = format!("http://{}", chat.local_addr().unwrap());
    let primary = thread::spawn(move || {
        let direct = direct();
        let room = world_item("one", 30, false);
        let mut poll = boot(&chat, false, &[room.clone(), direct.clone()]);
        let request_id = membership_id("one", MEMBER);
        for (response_id, state) in [
            (membership_id("other", MEMBER), 2),
            (membership_id("one", MEMBER), 2),
            (membership_id("one", MEMBER), 3),
        ] {
            let (mut socket, body) = next_rpc_with_body(&chat, "get_membership", "AUTH=registered");
            let mut expected = Vec::new();
            part(&mut expected, 2, &request_id);
            part(
                &mut expected,
                100,
                &[16, 3, 24, 138, 205, 255, 142, 131, 71],
            );
            assert_eq!(body, expected);
            let mut row = Vec::new();
            part(&mut row, 1, &response_id);
            number(&mut row, 3, state);
            let mut response = Vec::new();
            part(&mut response, 2, &row);
            reply(socket.get_mut(), STANDARD.encode(response).as_bytes(), "");
        }
        respond(
            &chat,
            "paginated_world",
            "AUTH=registered",
            WORLD_REQUEST,
            &directory_page(20, &[room, direct]),
        );
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let auxiliary = thread::spawn(move || {
        let mut socket = request_people(&people, &chat_origin, "bootstrap-key", "empty");
        reply(socket.get_mut(), b"[[[]]]", "");
    });
    owner
        .start_loopback(
            crate::service_wire::host::runtime::GoogleStart {
                punctual_key: Some("bootstrap-key".into()),
                ..bootstrap()
            },
            transport,
            cookies,
        )
        .unwrap();
    time::timeout(Duration::from_secs(5), ready(&owner))
        .await
        .unwrap();
    assert_eq!(
        successful(receive(search(&owner, "search", "empty")).await),
        json!([])
    );
    for state in ["unknown", "member", "notMember"] {
        assert_eq!(membership(&owner, state, MEMBER, "space/one").await, state);
    }
    assert_eq!(
        membership(&owner, "direct", "bot", "dm/pair").await,
        "member"
    );
    owner.stop_google("cache".into()).unwrap();
    primary.join().unwrap();
    auxiliary.join().unwrap();
}

fn setup() -> (TcpListener, TcpListener, WebChannelHttp, PeopleCookies) {
    let (chat, transport) = fixture();
    let people = TcpListener::bind("127.0.0.1:0").unwrap();
    let people_address = people.local_addr().unwrap();
    let url = Url::parse(&format!("http://{people_address}{PEOPLE_PATH}")).unwrap();
    let mut cookies = Cookies::new(chat.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    (
        chat,
        people,
        transport.with_people_endpoint(url),
        PeopleCookies {
            chat: cookies,
            people_address,
        },
    )
}

struct PeopleCookies {
    chat: Cookies,
    people_address: SocketAddr,
}

impl CookieStore for PeopleCookies {
    fn cookie_header(&mut self, url: &Url) -> Result<Option<String>, CredentialUnavailable> {
        if url.port() == Some(self.people_address.port()) {
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert_eq!(url.path(), PEOPLE_PATH);
            assert!(url.query().is_none());
            return Ok(Some(COOKIE.into()));
        }
        self.chat.cookie_header(url)
    }

    fn absorb(&mut self, url: &Url, fields: &[HeaderValue]) -> Result<(), CredentialUnavailable> {
        self.chat.absorb(url, fields)
    }
}

fn request_people(
    listener: &TcpListener,
    origin: &str,
    key: &str,
    query: &str,
) -> BufReader<TcpStream> {
    let (mut socket, request) = accept(listener);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, PEOPLE_PATH);
    assert_eq!(request.header("cookie"), COOKIE);
    assert_eq!(request.header("content-type"), "application/json+protobuf");
    assert_eq!(request.header("origin"), origin);
    assert_eq!(request.header("x-goog-api-key"), key);
    assert_eq!(request.header("x-goog-authuser"), "2");
    assert_eq!(request.header("x-user-agent"), "grpc-web-javascript/0.1");
    let proof = request
        .header("authorization")
        .strip_prefix("SAPISIDHASH ")
        .unwrap();
    let (timestamp, signature) = proof.split_once('_').unwrap();
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(timestamp.parse::<u64>().unwrap().abs_diff(wall) <= 5);
    let computed = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{timestamp} directory-proof= {origin}").as_bytes(),
    );
    assert_eq!(
        signature,
        computed
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let mut body = vec![0; request.header("content-length").parse().unwrap()];
    socket.read_exact(&mut body).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!([
            query,
            null,
            null,
            ["DYNAMITE_WEB"],
            40,
            null,
            null,
            [null, null, [null, 2]],
            ["DYNAMITE_WEB", null, 2]
        ])
    );
    socket
}

fn search(
    owner: &EmbeddedHost,
    id: &str,
    query: &str,
) -> crate::service_wire::host::runtime::PendingRequest {
    submit_control(
        owner,
        id,
        "searchPeople",
        json!({"query":query}),
        context("session"),
    )
}

fn membership_id(room: &str, user: &str) -> Vec<u8> {
    let mut member_id = Vec::new();
    part(&mut member_id, 1, user.as_bytes());
    let mut member = Vec::new();
    part(&mut member, 1, &member_id);
    let mut space_id = Vec::new();
    part(&mut space_id, 1, room.as_bytes());
    let mut group = Vec::new();
    part(&mut group, 1, &space_id);
    let mut id = Vec::new();
    part(&mut id, 1, &member);
    part(&mut id, 3, &group);
    id
}

async fn membership(owner: &EmbeddedHost, id: &str, member: &str, room: &str) -> Value {
    successful(
        receive(submit_control(
            owner,
            id,
            "getMembership",
            json!({"memberID":member,"conversationID":room}),
            context("session"),
        ))
        .await,
    )["state"]
        .clone()
}
