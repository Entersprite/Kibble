use super::{
    managed_batch::{BatchCookies, batch_context, batch_request, direct},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_own_status::{boot, bootstrap},
    recovery::{number, part},
    *,
};
use crate::{service_wire::host::runtime::EmbeddedHost, storage::ProjectionQuery};
use std::string::ToString;

const FIRST: i64 = 1_790_000_000_123_456;
const RPC: &str = "SBNmJb";
const TEXT: &str = "See the guide 🦊 https://chat.google.com/u/0/room/one/topic/message, then https://chat.google.com/dm/pair.";

#[tokio::test]
async fn search_pages_keep_provider_scope_and_fence_redaction_without_projecting_hits() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false), direct()]);
        let (mut first, reqid, payload) =
            batch_request(&listener, "BATCH=initial", RPC, "/app/search");
        let query_id = payload[5].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(query_id).is_ok());
        let filter = json!([
            [],
            [["peer"]],
            [null, "1790000010000000"],
            [[2]],
            query_id,
            [[[["self"]]]],
            1,
            [[[[[[1]]]]], [[[1]]]]
        ]);
        assert_eq!(
            payload,
            json!([
                null,
                null,
                null,
                "guide",
                null,
                query_id,
                filter,
                null,
                [2],
                null,
                0,
                null,
                1
            ])
        );
        let annotations = json!([
            [8, 0, 4, null, null, null, null, [13]],
            [{"2":0,"3":3,"7":[{"1":" Guide ","3":"https://images.example/card.png",
                "7":[null,null,"https://example.com/guide"]}]}]
        ]);
        respond_page(
            &mut first,
            Some("two"),
            vec![
                hit("pair", "visible", FIRST + 1_000_000, annotations),
                hit("other", "foreign", FIRST + 1_000_000, json!([])),
                hit("pair", "old", FIRST, json!([])),
                hit("pair", "deleted", FIRST + 1_000_000, json!([])),
                json!([["malformed"], 2]),
            ],
        );
        history(&listener);
        let (mut second, nextid, mut next) =
            batch_request(&listener, "BATCH=initial", RPC, "/app/search");
        assert_eq!(nextid, reqid + 100_000);
        assert!(
            next[7]
                .as_i64()
                .is_some_and(|value| value > 1_700_000_000_000)
        );
        next[7] = Value::Null;
        let mut expected = payload.clone();
        expected[1] = json!("two");
        expected[6][4] = Value::Null;
        assert_eq!(next, expected);
        respond_page(
            &mut second,
            Some("three"),
            vec![hit("other", "other-page", FIRST + 1_000_000, json!([]))],
        );

        let (mut third, _, page) = batch_request(&listener, "BATCH=initial", RPC, "/app/search");
        assert_eq!(page[1], "three");
        respond_page(&mut third, Some("three"), vec![]);
        let (mut room, _, page) = batch_request(&listener, "BATCH=initial", RPC, "/app/search");
        assert_eq!(page[6][0], json!([null, ["space/one", "one", 2]]));
        assert_eq!(page[6][7], json!([null, null, null, [[[["one"]], 1]]]));
        respond_page(&mut room, None, vec![]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    owner
        .start_loopback(
            crate::service_wire::host::runtime::GoogleStart {
                batch: Some(batch_context()),
                ..bootstrap()
            },
            transport,
            BatchCookies::new(cookies),
        )
        .unwrap();
    assert_eq!(
        ready(&owner).await["capabilities"]["canSearchMessages"],
        true
    );
    owner
        .control(|host| {
            host.commit_loopback_events(
                "cache",
                "deleted-before-search",
                &[
                    br#"{"type":"messageReceived","message":{"id":"deleted","conversationID":"dm/pair","threadID":"topic","sender":"peer","text":"gone","createdAt":"2026-09-21T14:13:21.123456Z"}}"#,
                    br#"{"type":"messageDeleted","conversationID":"dm/pair","id":"deleted"}"#,
                ],
                now(),
            )
            .unwrap();
        })
        .unwrap();
    let query = json!({
        "text":"guide","from":"peer","conversation":"dm/pair","olderThan":"2026-09-21T14:13:30.000Z",
        "newerThan":"2026-09-21T14:13:20.123456Z",
        "hasFile":true,"hasLink":true,"mentionsMe":true,"order":"newest"
    });
    let first = successful(receive(search(&owner, "first", &query, Value::Null)).await);
    let matches = first["hits"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{first}");
    let row = &matches[0];
    assert_eq!(row["id"], "visible");
    assert_eq!(row["conversationID"], "dm/pair");
    assert_eq!(row["threadID"], "topic");
    assert_eq!(row["sender"], "peer");
    assert_eq!(row["isReply"], true);
    assert_eq!(row["createdAt"], "2026-09-21T14:13:21.123456Z");
    assert_eq!(row["links"][0]["start"], 0);
    assert_eq!(row["links"][0]["preview"]["title"], "Guide");
    assert_eq!(
        row["links"][1]["start"],
        "See the guide 🦊 ".encode_utf16().count()
    );
    assert_eq!(
        row["links"][1]["messageAddress"],
        json!({"conversation":"space/one","thread":"topic","message":"message"})
    );
    assert_eq!(
        row["links"][2]["messageAddress"],
        json!({"conversation":"dm/pair"})
    );
    assert!(row.get("content").is_none());
    let history = submit_control(
        &owner,
        "opening-hit",
        "loadMessages",
        json!({"conversationID":"dm/pair","cursor":"visible"}),
        context("session"),
    );
    assert_eq!(successful(receive(history).await)["messages"], json!([]));
    let mut other = query.clone();
    other["text"] = json!("other");
    assert_failure(
        receive(search(&owner, "wrong-query", &other, first["next"].clone())).await,
        "invalidRequest",
    );
    let second = successful(receive(search(&owner, "second", &query, first["next"].clone())).await);
    assert_eq!(second["hits"], json!([]));
    assert!(second["next"].is_string());
    assert_failure(
        receive(search(&owner, "third", &query, second["next"].clone())).await,
        "providerFailure",
    );
    let space = json!({"text":"room","conversation":"space/one"});
    let room = successful(receive(search(&owner, "room", &space, Value::Null)).await);
    assert_eq!(room, json!({"hits":[],"next":null}));

    let mut sqlite = database(&directory.0.join("service/Y2FjaGU=/service.sqlite"));
    sqlite
        .read(|storage| {
            storage.read_projection(ProjectionQuery::RawMessage(b"visible"), |_| {
                panic!("Search inserted a canonical message.")
            })
        })
        .unwrap();
    owner.stop_google("cache".into()).unwrap();
    server.join().unwrap();
}

fn search(
    owner: &EmbeddedHost,
    id: &str,
    query: &Value,
    cursor: Value,
) -> crate::service_wire::host::runtime::PendingRequest {
    submit_control(
        owner,
        id,
        "searchMessages",
        json!({"query":query,"cursor":cursor}),
        context("session"),
    )
}

fn hit(room: &str, id: &str, time: i64, annotations: Value) -> Value {
    json!([[{
        "3":[format!("dm/{room}"),room,5], "5":["peer"], "6":TEXT,
        "9":annotations, "12":time.to_string(), "18":[id,null,["topic"]], "58":true
    }], 2])
}

fn respond_page(socket: &mut BufReader<TcpStream>, next: Option<&str>, hits: Vec<Value>) {
    let mut payload = vec![Value::Null; 10];
    payload[0] = json!(next);
    payload[9] = json!(hits);
    let rows = json!([["wrb.fr", RPC, serde_json::to_string(&payload).unwrap()]]);
    reply(socket.get_mut(), format!(")]}}'\n{rows}\n").as_bytes(), "");
}

fn history(listener: &TcpListener) {
    let (mut socket, body) = next_rpc_with_body(listener, "list_topics", "AUTH=registered");
    let mut expected = Vec::new();
    number(&mut expected, 2, 50);
    number(&mut expected, 3, 50);
    let mut time = Vec::new();
    number(&mut time, 1, (FIRST + 1_000_000) as u64);
    let mut filter = Vec::new();
    part(&mut filter, 5, &time);
    part(&mut expected, 4, &filter);
    part(&mut expected, 8, &[26, 6, 10, 4, b'p', b'a', b'i', b'r']);
    number(&mut expected, 11, 2);
    part(
        &mut expected,
        100,
        &[16, 3, 24, 138, 205, 255, 142, 131, 71],
    );
    assert_eq!(body, expected);
    reply(socket.get_mut(), &[], "");
}
