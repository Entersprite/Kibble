use super::*;
use crate::{
    service_wire::{
        EventPage, RegistryLinkHistory,
        host::{ProviderDelivery, ProviderHandle},
    },
    storage::{Database, RegistryAccount},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use std::{fs, path::Path, string::ToString, sync::Arc, vec};

#[test]
fn attached_event_abi_pages_and_fences_the_real_journal() {
    let directory = Directory::new();
    let host = KibbleHost(EmbeddedHost::open(directory.0.clone(), "fixture".into()).unwrap());
    let provider = Arc::new(
        host.0
            .control(|endpoint| endpoint.open_provider("cache", now()))
            .unwrap()
            .unwrap(),
    );
    commit(&host, &provider, 0, 135);
    commit(&host, &provider, 1, 135);

    let first = attach(&host, "reader", "1");
    let token = first["value"]["id"].as_str().unwrap();
    assert_eq!(attach(&host, "reader", "1")["value"]["id"], token);
    let (denied, denial) = Stream::open(&host, "other", Some(token), 0);
    assert!(denial.0.is_null());
    assert_eq!(denied, (FAILED, b"clientAttachmentExpired".to_vec()));
    let ((status, initial), reader) = Stream::open(&host, "reader", Some(token), 0);
    assert_eq!(status, OK);
    let first_page = EventPage::decode(&initial).unwrap();
    assert_eq!(first_page.checkpoint.sequence, 256);
    assert!(first_page.has_more);
    assert!(first_page.events.iter().all(|event| !event.is_live_arrival));
    let replay = exchange(
        &host,
        0,
        "reader",
        &request("readEvents", read_at(None, 256), None),
    );
    let second = EventPage::decode(&serde_json::to_vec(&replay["value"]).unwrap()).unwrap();
    assert_eq!(second.checkpoint.sequence, 270);
    assert!(!second.has_more);
    assert!(second.events.iter().all(|event| !event.is_live_arrival));
    assert_eq!(reader.next(), (EVENTS_PENDING, vec![]));

    let other = attach(&host, "other", "1");
    let other_token = other["value"]["id"].as_str().unwrap();
    let ((status, _), other_reader) = Stream::open(&host, "other", Some(other_token), 270);
    assert_eq!(status, OK);
    commit(&host, &provider, 2, 1);
    let live = reader.page();
    assert_eq!(live.checkpoint.sequence, 271);
    assert!(live.events[0].is_live_arrival);
    assert_eq!(other_reader.page().checkpoint.sequence, 271);

    // A false detach cannot revoke another session. A higher generation
    // revokes the old reader and suppresses frames it had yet to take.
    detach(&host, "other", token);
    assert_eq!(reader.next(), (EVENTS_PENDING, vec![]));
    commit(&host, &provider, 3, 1);
    let replacement = attach(&host, "reader", "2");
    let renewed = replacement["value"]["id"].as_str().unwrap();
    assert_ne!(renewed, token);
    assert_eq!(reader.next(), (FAILED, b"clientAttachmentExpired".to_vec()));
    assert_eq!(other_reader.page().checkpoint.sequence, 272);
    let ((status, resumed), attached) = Stream::open(&host, "reader", Some(renewed), 271);
    assert_eq!(status, OK);
    let replayed = EventPage::decode(&resumed).unwrap();
    assert_eq!(replayed.checkpoint.sequence, 272);
    assert!(!replayed.events[0].is_live_arrival);

    // A stalled reader gets a bounded prefix and an explicit resync signal.
    // The other session stays current by consuming each published frame.
    for index in 4..13 {
        commit(&host, &provider, index, 1);
        assert_eq!(other_reader.page().checkpoint.sequence, 269 + index as u64);
    }
    for sequence in 273..281 {
        assert_eq!(attached.page().checkpoint.sequence, sequence);
    }
    assert_eq!(
        attached.next(),
        (FAILED, b"resynchronizationRequired".to_vec())
    );
    detach(&host, "reader", renewed);
    assert_eq!(
        attach(&host, "reader", "2")["value"]["code"],
        "clientAttachmentExpired"
    );
    assert_eq!(other_reader.next(), (EVENTS_PENDING, vec![]));
    host.0
        .control(move |endpoint| endpoint.close_provider(&provider))
        .unwrap();
    assert_eq!(
        other_reader.next(),
        (FAILED, b"clientAttachmentExpired".to_vec())
    );
}

struct Stream(*mut KibbleHostEvents);

impl Stream {
    fn open(
        host: &KibbleHost,
        session: &str,
        token: Option<&str>,
        sequence: u64,
    ) -> ((i32, Vec<u8>), Self) {
        let request = request("readEvents", read_at(token, sequence), None);
        let session = trusted(session);
        let mut pointer = core::ptr::null_mut();
        let mut frame = Vec::new();
        // SAFETY: this call borrows the request, session and out parameters synchronously.
        let status = unsafe {
            kibble_host_events_open(
                core::ptr::from_ref(host).cast_mut(),
                bytes(&request),
                bytes(&session),
                &mut pointer,
                Some(record),
                core::ptr::from_mut(&mut frame).cast(),
            )
        };
        ((status, frame), Self(pointer))
    }

    fn next(&self) -> (i32, Vec<u8>) {
        let mut frame = Vec::new();
        // SAFETY: the test has exclusive use of the live stream and out parameter.
        let status = unsafe {
            kibble_host_events_next(self.0, Some(record), core::ptr::from_mut(&mut frame).cast())
        };
        (status, frame)
    }

    fn page(&self) -> EventPage {
        let (status, bytes) = self.next();
        assert_eq!(status, OK);
        EventPage::decode(&bytes).unwrap()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: this wrapper consumes one unique returned handle, or null on refusal.
        unsafe { kibble_host_events_close(self.0) }
    }
}

fn attach(host: &KibbleHost, session: &str, generation: &str) -> Value {
    exchange(
        host,
        0,
        session,
        &request(
            "attachAccountClient",
            json!({"generation":generation}),
            Some(30),
        ),
    )
}

fn detach(host: &KibbleHost, session: &str, token: &str) {
    let result = exchange(
        host,
        0,
        session,
        &request("detachAccountClient", json!({"attachmentID":token}), None),
    );
    assert_eq!(result["value"], json!({}));
}

fn exchange(host: &KibbleHost, lane: u32, session: &str, request: &[u8]) -> Value {
    let session = trusted(session);
    let mut frame = Vec::new();
    // SAFETY: all buffers are live until the exchange returns.
    let status = unsafe {
        kibble_host_exchange(
            core::ptr::from_ref(host).cast_mut(),
            lane,
            bytes(request),
            bytes(&session),
            Some(record),
            core::ptr::from_mut(&mut frame).cast(),
        )
    };
    assert_eq!(status, OK);
    let value: Value = serde_json::from_slice(&frame).unwrap();
    value["result"].clone()
}

extern "C" fn record(out: *mut c_void, frame: Bytes) {
    // SAFETY: the test supplied one writable vector; the callback borrows an entire frame.
    unsafe { &mut *out.cast::<Vec<u8>>() }.extend_from_slice(unsafe { frame.borrow() }.unwrap());
}

fn commit(host: &KibbleHost, provider: &Arc<ProviderHandle>, batch: usize, count: usize) {
    let provider = provider.clone();
    host.0
        .control(move |endpoint| {
            let state = br#"{"type":"connectionStateChanged","state":{"type":"connected"}}"#;
            let events = vec![state.as_slice(); count];
            endpoint.commit_provider(
                &provider,
                &ProviderDelivery {
                    id: &std::format!("batch-{batch}"),
                    events: &events,
                    previous_checkpoint: None,
                    checkpoint: None,
                    is_live: true,
                },
                now(),
            )
        })
        .unwrap()
        .unwrap();
}

fn request(operation: &str, payload: Value, deadline: Option<i64>) -> Vec<u8> {
    let mut header = json!({"version":{"major":1,"minor":0},"requestID":operation,
        "accountID":"cache","accountRevision":"initial:cache"});
    if let Some(seconds) = deadline {
        header["deadline"] = json!((now() + TimeDelta::seconds(seconds)).to_rfc3339());
    }
    serde_json::to_vec(&json!({"header":header,"operation":operation,"payload":payload})).unwrap()
}

fn read_at(token: Option<&str>, sequence: u64) -> Value {
    json!({"limit":256,"cursor":{"accountID":"cache","streamID":"stream","sequence":sequence.to_string()},
        "clientAttachmentID":token})
}

fn trusted(session: &str) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"principal":"owner","device":"desktop","session":session,
        "grants":["cache"],"allAccounts":false,"canLink":false}),
    )
    .unwrap()
}

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

fn bytes(data: &[u8]) -> Bytes {
    Bytes {
        data: data.as_ptr(),
        size: data.len(),
    }
}

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let directory =
            Self(std::env::temp_dir().join(std::format!("kibble-stream-{}", uuid::Uuid::new_v4())));
        let account = directory.0.join("service/Y2FjaGU=");
        fs::create_dir_all(&account).unwrap();
        let open =
            |path: &Path| Database::open(&CString::new(path.to_str().unwrap()).unwrap()).unwrap();
        open(&directory.0.join("registry.sqlite"))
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
                    |left, right| left == right,
                )
            })
            .unwrap();
        open(&account.join("service.sqlite"))
            .write(|storage| {
                storage.initialize_account_database(b"stream")?;
                storage.initialize_notifications(b"desktop")
            })
            .unwrap();
        directory
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
