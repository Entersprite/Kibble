use super::{
    managed_call_driver::{control, device, next, read, report, signal},
    managed_commands::{assert_failure, context, receive, successful},
    managed_directory::ready,
    managed_meeting_links::{MeetingCookies, request as meet_request, resolve_request, space},
    managed_own_status::{boot, bootstrap},
    *,
};
use crate::{
    service::Failure,
    service_wire::host::{
        EndpointError,
        runtime::{EmbeddedHost, PendingRequest},
    },
    storage::Error,
};

const CODE: &str = "abc-defg-hij";
const URL: &str = "https://meet.google.com/abc-defg-hij";
const RAISE: &str = "controlCallInteraction";
const ACTIVITY: &str = "performCallActivity";
const INVITE: &str = "inviteCallParticipant";
const CREATE_INVITE: &str = "MeetingInviteService/CreateMeetingInvite";
const CANCEL_INVITE: &str = "MeetingInviteService/CancelMeetingInvite";
const CALL: &str = "c9cee47a-a53f-4328-9a62-f0cfc15173cc";
const PARTICIPANT: &str = "d2883098-6863-484b-936b-fd92f823f708";
const REQUEST: &str = "eda70708-7a64-4589-b21a-5c7231e47243";
const FOREIGN: &str = "41ae1a2e-7271-4897-9786-48a394e90670";

#[tokio::test]
async fn active_call_scopes_controls_and_projects_only_the_bound_driver_metadata() {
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
    let provider = thread::spawn(move || {
        let mut poll = boot(&chat, false, &[world_item("one", 30, false)]);
        assert_eq!(poll.read(&mut [0]).unwrap(), 0);
    });
    let (send_invite_body, receive_invite_body) = mpsc::channel();
    let meet = thread::spawn(move || meet_fixture(&meet, receive_invite_body));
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
        let initial = successful(receive(read(&owner, None)).await);
        let source = initial["version"].as_str().unwrap().split_once(':').unwrap().0;
        let join = submit_control(&owner, "join", "joinMeetingCall",
            json!({"sourceID":source,"callID":CALL,"url":URL}), context("session"));
        let work = next(&owner).await;
        let ticket = &work["ticket"];
        report(&owner, json!({"ticket":ticket,"kind":"outcome","command":work["command"],"accepted":true}));
        successful(receive(join).await);
        let hand = json!({"raised":true});
        assert_failure(receive(command(&owner, source, RAISE, hand.clone(), "session")).await, "notAuthorized");
        report(&owner, json!({"ticket":ticket,"kind":"progress","phase":"connected","muted":false}));
        assert_failure(receive(command(&owner, source, RAISE, hand.clone(), "session")).await, "unsupportedOperation");
        assert_eq!(try_report(&owner, json!({"ticket":ticket,"kind":"interaction","callID":CALL,
            "interaction":{"joinURL":"https://meet.google.com/xyz-lmno-pqr","canInvite":true}})), Err(Error::Invalid));
        assert_eq!(try_report(&owner, json!({"ticket":ticket,"kind":"participants","callID":FOREIGN,
            "participants":[]})), Err(Error::StaleAccount));
        let participant = json!({"id":PARTICIPANT,"displayName":"Fixture guest","isLocal":false,
            "isPresentation":false,"role":"participant","microphoneMuted":true,"handRaised":true,
            "handRaisedAt":"2026-11-28T10:02:03.000Z","isSpeaking":false});
        assert_eq!(try_report(&owner, json!({"ticket":ticket,"kind":"participants","callID":CALL,
            "participants":[participant,participant]})), Err(Error::Invalid));

        let connected = successful(receive(read(&owner, None)).await);
        let watched = read(&owner, connected["version"].as_str());
        report(&owner, json!({"ticket":ticket,"kind":"participants","callID":CALL,"participants":[participant]}));
        assert_eq!(successful(receive(watched).await)["participants"], json!([participant]));
        let metadata = json!({"joinURL":URL,"canInvite":true,"canRaiseHand":true,
            "dialIn":{"phoneNumber":"+1 555 555 0101","pin":"23","regionCode":"US"},
            "dialInNumbersURL":"https://tel.meet/abc-defg-hij?hs=5",
            "activities":{"availableActions":["recording","muteParticipants"],"recordingCaptionLanguages":["en"],
                "messages":[{"id":PARTICIPANT,"sender":"Fixture guest","text":"Synthetic"}]}});
        report(&owner, json!({"ticket":ticket,"kind":"interaction","callID":CALL,"interaction":metadata}));
        let readback = successful(receive(read(&owner, None)).await);
        assert_eq!(readback["interaction"], metadata);
        assert!(!format!("{readback}").contains("private-fixture-token"));
        assert_failure(receive(command(&owner, source, RAISE, hand.clone(), "other-client")).await, "notAuthorized");
        assert_failure(receive(command(&owner, FOREIGN, RAISE, hand.clone(), "session")).await, "staleCallSource");

        let pending = command(&owner, source, RAISE, hand, "session");
        let raised = next(&owner).await;
        assert_eq!(raised["action"], json!({"kind":"hand","raised":true}));
        assert_failure(receive(command(&owner, source, RAISE, json!({"raised":false}), "session")).await, "deviceBusy");
        outcome(&owner, &raised, true);
        successful(receive(pending).await);

        for (activity, failure) in [
            (json!({"action":"recording","enabled":true,"recordingCaptionLanguage":"fr"}), "unsupportedOperation"),
            (json!({"action":"recording","enabled":false,"recordingCaptionLanguage":"en"}), "unsupportedOperation"),
            (json!({"action":"createPoll"}), "unsupportedOperation"),
            (json!({"action":"muteParticipants","participantIDs":[PARTICIPANT,PARTICIPANT]}), "invalidRequest"),
        ] {
            assert_failure(receive(command(&owner, source, ACTIVITY,
                json!({"requestID":REQUEST,"activity":activity}), "session")).await, failure);
        }
        let activity = json!({"requestID":REQUEST,"activity":{"action":"recording","recordingCaptionLanguage":"en"}});
        let pending = command(&owner, source, ACTIVITY, activity.clone(), "session");
        let work = next(&owner).await;
        assert_eq!(work["action"], json!({"kind":"activity","activity":activity["activity"]}));
        outcome(&owner, &work, false);
        assert_failure(receive(pending).await, "providerFailure");
        assert_failure(receive(command(&owner, source, ACTIVITY, activity, "session")).await, "operationConflict");

        let denied = Some(EndpointError::Refused(Failure::NotAuthorized));
        let unbound = invite_body("spaces/fictional", "guest", REQUEST);
        assert_eq!(signal(&owner, ticket, "device", CREATE_INVITE, &unbound).await.err(), denied);
        let invitation = json!({"invitationID":REQUEST,"memberID":"guest"});
        let pending = command(&owner, source, INVITE, invitation.clone(), "session");
        let asked = next(&owner).await;
        assert_eq!(asked["action"], json!({"kind":"invite","memberID":"guest"}));
        let command_id = asked["command"].as_str().unwrap();
        for wrong in [
            invite_body("spaces/foreign", "guest", command_id),
            invite_body("spaces/fictional", "other", command_id),
            unbound,
        ] {
            assert_eq!(signal(&owner, ticket, "device", CREATE_INVITE, &wrong).await.err(), denied);
        }
        let body = invite_body("spaces/fictional", "guest", command_id);
        send_invite_body.send(body.clone()).unwrap();
        signal(&owner, ticket, "device", CREATE_INVITE, &body).await.unwrap();
        assert_eq!(signal(&owner, ticket, "device", CREATE_INVITE, &body).await.err(), denied);
        outcome(&owner, &asked, true);
        successful(receive(pending).await);
        assert_failure(receive(command(&owner, source, INVITE, invitation, "session")).await, "operationConflict");

        let cleared = read(&owner, readback["version"].as_str());
        report(&owner, json!({"ticket":ticket,"kind":"participants","callID":CALL}));
        assert!(successful(receive(cleared).await).get("participants").is_none());
        let stopping = control(&owner, source, CALL, "hangUp", None, "session");
        assert_eq!(next(&owner).await["kind"], "stop");
        assert_eq!(try_report(&owner, json!({"ticket":ticket,"kind":"interaction","callID":CALL,
            "interaction":metadata})), Err(Error::StaleAccount));
        signal(&owner, ticket, "device", CANCEL_INVITE, b"\x0a\x0dguest-receipt").await.unwrap();
        assert_eq!(signal(&owner, ticket, "device", CANCEL_INVITE, b"\x0a\x0dguest-receipt").await.err(),
            Some(EndpointError::Refused(Failure::AccountDisabled)));
        report(&owner, json!({"ticket":ticket,"kind":"closed","failed":false}));
        let ended = successful(receive(stopping).await);
        assert_eq!(ended["meetingCall"]["phase"], "ended");
        assert!(ended.get("interaction").is_none());
        assert!(ended.get("participants").is_none());
    }).await.unwrap();
    owner.stop_google("cache".into()).unwrap();
    tokio::task::spawn_blocking(move || {
        provider.join().unwrap();
        meet.join().unwrap();
    })
    .await
    .unwrap();
}

fn command(
    owner: &EmbeddedHost,
    source: &str,
    op: &str,
    mut payload: Value,
    session: &str,
) -> PendingRequest {
    payload["sourceID"] = json!(source);
    payload["callID"] = json!(CALL);
    submit_control(owner, "call-control", op, payload, context(session))
}

fn meet_fixture(meet: &TcpListener, invite: mpsc::Receiver<Vec<u8>>) {
    let mut opened = resolve_request(meet, CODE);
    reply(
        opened.get_mut(),
        space(CODE, URL).as_bytes(),
        "X-Goog-Meeting-Token: private-fixture-token\r\n",
    );
    let mut invited = meet_request(
        meet,
        CREATE_INVITE,
        &invite.recv_timeout(Duration::from_secs(10)).unwrap(),
        None,
        Some("device-fixture-token"),
    );
    reply(
        invited.get_mut(),
        STANDARD.encode(b"\x0a\x0dguest-receipt").as_bytes(),
        "",
    );
    let mut cancelled = meet_request(
        meet,
        CANCEL_INVITE,
        b"\x0a\x0dguest-receipt",
        None,
        Some("device-fixture-token"),
    );
    reply(cancelled.get_mut(), b"", "");
}

fn invite_body(space: &str, member: &str, request: &str) -> Vec<u8> {
    let mut body = Vec::new();
    let mut callee = Vec::new();
    part(&mut body, 1, space.as_bytes());
    part(&mut callee, 2, member.as_bytes());
    part(&mut body, 2, &callee);
    number(&mut body, 3, 2);
    number(&mut body, 4, 1);
    part(&mut body, 12, request.to_ascii_uppercase().as_bytes());
    body
}

fn try_report(owner: &EmbeddedHost, frame: Value) -> Result<(), Error> {
    let frame = serde_json::from_value(frame).unwrap();
    owner
        .control(move |host| host.report_call_work(&device(), frame))
        .unwrap()
}

fn outcome(owner: &EmbeddedHost, work: &Value, accepted: bool) {
    report(
        owner,
        json!({"ticket":work["ticket"],"kind":"outcome","command":work["command"],"accepted":accepted}),
    );
}
