use super::{managed_own_status::bootstrap, *};
use crate::service_wire::host::runtime::{CustodyReport, EmbeddedHost};

#[tokio::test]
async fn startup_authentication_loss_is_durable_and_resumes_after_restart() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    owner.enable_account_custody().unwrap();

    startup_rejection(&owner, "503 Service Unavailable").await;
    time::timeout(Duration::from_secs(5), async {
        while owner.google_start_targets().unwrap().is_empty() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("transport failure leaves the account eligible for provider startup");
    assert!(owner.next_custody_work().unwrap().is_none());

    startup_rejection(&owner, "401 Unauthorized").await;
    let work = custody_work(&owner).await;
    assert_eq!(work["kind"], "drainProvider");
    assert_eq!(work["account"], "cache");
    assert_eq!(account(&owner)["authenticationState"], "erasing");
    assert!(owner.google_start_targets().unwrap().is_empty());
    assert!(directory.0.join("service/Y2FjaGU=/service.sqlite").exists());
    drop(owner);

    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    owner.enable_account_custody().unwrap();
    settle_cleanup(&owner).await;
    assert!(!directory.0.join("service/Y2FjaGU=").exists());
}

#[tokio::test]
async fn webchannel_authentication_loss_retires_only_the_current_credential_generation() {
    let directory = Directory::new();
    drop(directory.host());
    let owner = EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap();
    owner.enable_account_custody().unwrap();
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        respond(
            &listener,
            "get_self_user_status",
            "AUTH=original",
            &[],
            &identity("self"),
        );
        register(&listener);
        let (mut socket, request) = handshake(&listener);
        assert!(request.target.starts_with("/u/2/webchannel/events?"));
        reject(socket.get_mut(), "401 Unauthorized");
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    settle_cleanup(&owner).await;
    server.join().unwrap();
}

async fn startup_rejection(owner: &EmbeddedHost, status: &'static str) {
    let (listener, transport) = fixture();
    let mut cookies = Cookies::new(listener.local_addr().unwrap());
    cookies.prefix = "/u/2/";
    let server = thread::spawn(move || {
        let (mut socket, _) =
            next_rpc_with_body(&listener, "get_self_user_status", "AUTH=original");
        reject(socket.get_mut(), status);
    });
    owner
        .start_loopback(bootstrap(), transport, cookies)
        .unwrap();
    tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
}

fn reject(socket: &mut TcpStream, status: &str) {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
}

async fn settle_cleanup(owner: &EmbeddedHost) {
    let drain = custody_work(owner).await;
    assert_eq!(drain["kind"], "drainProvider");
    assert_eq!(drain["account"], "cache");
    owner.stop_google("cache".into()).unwrap();
    acknowledge(owner, drain);
    let erase = custody_work(owner).await;
    assert_eq!(erase["kind"], "eraseGeneration");
    assert_eq!(erase["account"], "cache");
    assert_eq!(erase["generation"], "test");
    acknowledge(owner, erase);
    time::timeout(Duration::from_secs(5), async {
        while account(owner)["authenticationState"] != "required" {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cleanup makes the account require reconnect");
    let settled = account(owner);
    assert_eq!(settled["selfID"], "self");
    assert!(owner.google_start_targets().unwrap().is_empty());
    assert!(owner.next_custody_work().unwrap().is_none());
}

async fn custody_work(owner: &EmbeddedHost) -> Value {
    time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(work) = owner.next_custody_work().unwrap() {
                break serde_json::to_value(work).unwrap();
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the service requested cleanup")
}

fn acknowledge(owner: &EmbeddedHost, work: Value) {
    let report: CustodyReport = serde_json::from_value(json!({
        "ticket": work["ticket"],
        "succeeded": true,
    }))
    .unwrap();
    assert!(owner.report_custody_work(report).unwrap());
}

fn account(owner: &EmbeddedHost) -> Value {
    let bytes = owner
        .control(|host| {
            host.account_snapshot(
                br#"{"header":{"version":{"major":1,"minor":0},"requestID":"accounts"},
                    "operation":"watchAccounts","payload":{}}"#,
                TRUSTED,
                now(),
            )
        })
        .unwrap()
        .unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["accounts"][0].clone()
}
