use super::{
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_history::{message, topic},
    managed_management::group,
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::service_wire::host::runtime::{EmbeddedHost, PendingRequest};

const AUTH: &str = "AUTH=registered";
const HEADER: &[u8] = &[16, 3, 24, 138, 205, 255, 142, 131, 71];

#[tokio::test]
async fn card_actions_verify_fresh_address_and_never_resubmit_uncertain_requests() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let mut poll = boot(&listener, false, &[world_item("one", 30, false)]);
        read(&listener, "foreign", false);
        read(&listener, "card", true);
        read(&listener, "card", false);
        let mut card = Vec::new();
        part(&mut card, 1, &heading("Complete"));
        let mut answer = Vec::new();
        part(&mut answer, 3, &card);
        part(&mut answer, 4, b"https://example.invalid/setup");
        apply(&listener, &answer);

        read(&listener, "card", false);
        apply(&listener, &[8, 1]); // Unhandled provider status.
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });

    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    time::timeout(Duration::from_secs(12), async {
        assert!(
            ready(&owner).await["capabilities"]["extendedFlags"]
                .as_array()
                .unwrap()
                .contains(&json!("cardActions"))
        );
        assert_failure(receive(send(&owner, "foreign")).await, "providerFailure");
        assert_failure(
            receive(send(&owner, "unknown-action")).await,
            "notAuthorized",
        );
        let applied = successful(receive(send(&owner, "apply")).await);
        assert_eq!(
            applied["card"]["header"]["title"]["runs"][0]["text"],
            "Complete"
        );
        assert_eq!(applied["setupURL"], "https://example.invalid/setup");
        assert_eq!(successful(receive(send(&owner, "apply")).await), applied);
        assert_failure(receive(send(&owner, "uncertain")).await, "operationUnknown");
        assert_failure(receive(send(&owner, "uncertain")).await, "operationUnknown");
    })
    .await
    .unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn send(owner: &EmbeddedHost, id: &str) -> PendingRequest {
    let token = STANDARD.encode(
        serde_json::to_vec(&json!({
            "action":STANDARD.encode(action(false)), "bot":STANDARD.encode(bot())
        }))
        .unwrap(),
    );
    submit_control(
        owner,
        id,
        "invokeCardAction",
        json!({
            "operationID":id, "action":{
                "conversation":"space/one", "thread":"topic", "message":"card",
                "action":{"id":token,"label":"Complete"}
            }
        }),
        context("session"),
    )
}

fn address() -> Vec<u8> {
    let mut parent = Vec::new();
    part(&mut parent, 4, &topic("one", "topic"));
    let mut id = Vec::new();
    part(&mut id, 1, &parent);
    part(&mut id, 2, b"card");
    id
}

fn heading(text: &str) -> Vec<u8> {
    let mut title = Vec::new();
    part(&mut title, 1, text.as_bytes());
    let mut header = Vec::new();
    part(&mut header, 1, &title);
    header
}

fn action(unknown: bool) -> Vec<u8> {
    let mut action = Vec::new();
    part(&mut action, 1, b"completeTask");
    if unknown {
        number(&mut action, 18, 1);
    }
    action
}

fn bot() -> Vec<u8> {
    let mut bot = Vec::new();
    part(&mut bot, 1, b"fixture-bot");
    number(&mut bot, 2, 1);
    bot
}

fn read(listener: &TcpListener, id: &str, unknown: bool) {
    let mut click = Vec::new();
    part(&mut click, 2, &action(unknown));
    let mut command = Vec::new();
    part(&mut command, 1, b"Complete");
    part(&mut command, 2, &click);
    let mut card = Vec::new();
    part(&mut card, 1, &heading("Task"));
    part(&mut card, 3, &command);
    let mut attachment = Vec::new();
    part(&mut attachment, 5, &bot());
    part(&mut attachment, 7, &card);
    let mut row = message("one", "topic", id, 1_790_000_000_123_456);
    part(&mut row, 15, &attachment);
    number(&mut row, 28, 1);
    let mut response = Vec::new();
    part(&mut response, 1, &row);

    let mut request = Vec::new();
    part(&mut request, 1, &address());
    part(&mut request, 100, HEADER);
    respond(listener, "get_message", AUTH, &request, &response);
}

fn apply(listener: &TcpListener, result: &[u8]) {
    let mut request = Vec::new();
    number(&mut request, 1, 1);
    part(&mut request, 2, &address());
    part(&mut request, 3, &bot());
    part(&mut request, 4, &action(false));
    part(&mut request, 6, &group("one"));
    part(&mut request, 8, &topic("one", "topic"));
    part(&mut request, 9, HEADER);
    respond(listener, "submit_form_action", AUTH, &request, result);
}
