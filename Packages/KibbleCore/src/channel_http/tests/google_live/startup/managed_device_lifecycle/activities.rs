use super::*;

const SETTINGS: &str = "MeetingSpaceService/UpdateMeetingSpace";
const VOTE_POLL: &str = "MeetingPollService/SubmitPollAnswer";
const ANSWER: &str = "MeetingQuestionService/UpdateQuestion";
const INITIALIZE: &str = "MeetingBreakoutStateService/InitializeBreakoutState";
const ASSIGN: &str = "MeetingBreakoutStateService/ConfigureBreakoutSessions";
const RAISE: &str = "MeetingHandRaiseService/CreateHandRaise";
const LOWER: &str = "MeetingHandRaiseService/DeleteHandRaise";
const POLL: &str = "pollSeries/current/polls/example";
const QUESTION: &str = "questionSeries/current/questions/example";
const PERSON: &str = "spaces/fictional/users/member";
const ROOM: &str = "7232ba75-5d70-4ba0-86da-069918e8f4cd";
const HAND: &str = "spaces/fictional/hands/local";
const REQUEST: &str = "c9cee47a-a53f-4328-9a62-f0cfc15173cc";

pub(super) async fn exercise(owner: &EmbeddedHost, ticket: &Value) {
    let denied = Some(EndpointError::Refused(Failure::NotAuthorized));
    let setting = json!({"hostSetting":{"setting":"allowJoiningBeforeHost",
        "enabled":false,"requestID":REQUEST}});
    assert_eq!(
        signal(owner, ticket, "device", SETTINGS, &string_field(1, SPACE))
            .await
            .err(),
        denied
    );
    assert_eq!(
        activity(owner, ticket, SETTINGS, setting.clone())
            .await
            .err(),
        denied
    );
    signal(owner, ticket, "device", SYNC, &selectors())
        .await
        .unwrap();
    activity(owner, ticket, SETTINGS, setting.clone())
        .await
        .unwrap();
    assert_eq!(
        activity(owner, ticket, SETTINGS, setting).await.err(),
        denied
    );
    assert_eq!(
        activity(
            owner,
            ticket,
            VOTE_POLL,
            json!({"votePoll":{"name":POLL,"option":"foreign"}})
        )
        .await
        .err(),
        denied
    );
    assert_eq!(
        activity(
            owner,
            ticket,
            VOTE_POLL,
            json!({"votePoll":{"name":"pollSeries/foreign/polls/example","option":"yes"}})
        )
        .await
        .err(),
        denied
    );
    activity(
        owner,
        ticket,
        VOTE_POLL,
        json!({"votePoll":{"name":POLL,"option":"yes"}}),
    )
    .await
    .unwrap();
    activity(
        owner,
        ticket,
        ANSWER,
        json!({"answerQuestion":{"name":QUESTION}}),
    )
    .await
    .unwrap();
    activity(owner, ticket, INITIALIZE, json!({"initializeRooms":{}}))
        .await
        .unwrap();
    assert_eq!(activity(owner, ticket, ASSIGN, json!({"assignRoom":{"room":ROOM,"people":["spaces/different/users/member"],"unassigning":[]}})).await.err(), denied);
    activity(
        owner,
        ticket,
        ASSIGN,
        json!({"assignRoom":{"room":ROOM,"people":[PERSON],"unassigning":[]}}),
    )
    .await
    .unwrap();
    assert!(
        activity(owner, ticket, RAISE, json!({"raiseHand":{}}))
            .await
            .is_err()
    );
    activity(owner, ticket, RAISE, json!({"raiseHand":{}}))
        .await
        .unwrap();
    signal(owner, ticket, "device", SYNC, &selectors())
        .await
        .unwrap();
    activity(owner, ticket, LOWER, json!({"lowerHand":{"name":HAND}}))
        .await
        .unwrap();
    // An older hand snapshot cannot restore an already observed deleted hand.
    signal(owner, ticket, "device", SYNC, &selectors())
        .await
        .unwrap();
    signal(owner, ticket, "device", SYNC, &selectors())
        .await
        .unwrap();
    assert_eq!(
        activity(owner, ticket, LOWER, json!({"lowerHand":{"name":HAND}}))
            .await
            .err(),
        denied
    );
}

async fn activity(
    owner: &EmbeddedHost,
    ticket: &Value,
    method: &str,
    command: Value,
) -> Result<BinaryReply, EndpointError> {
    transition(
        owner,
        ticket,
        method,
        TOKEN,
        json!({"kind":"activity","activity":command}),
    )
    .await
}

pub(super) fn fixture(meet: &TcpListener) {
    let request = selectors();
    respond_meet(meet, SYNC, &request, TOKEN, &snapshot(), "");

    let mut info = Vec::new();
    part(&mut info, 11, &[]);
    let mut resource = string_field(1, SPACE);
    part(&mut resource, 6, &info);
    part(&mut resource, 15, b"\x50\x00");
    let mut mask = string_field(1, "call_info.settings.allow_joining_before_host");
    mask.extend(string_field(1, "settings.allow_joining_before_host"));
    let mut write = update(&resource, &mask);
    write.extend(string_field(3, &REQUEST.to_ascii_uppercase()));
    respond_meet(meet, SETTINGS, &write, TOKEN, &[], "");

    let mut vote = string_field(1, POLL);
    part(&mut vote, 2, &string_field(1, "yes"));
    respond_meet(meet, VOTE_POLL, &vote, TOKEN, &[], "");
    let mut answer = question(false);
    number(&mut answer, 7, 2);
    let mut clone = Vec::new();
    part(&mut clone, 1, &answer);
    respond_meet(meet, ANSWER, &clone, TOKEN, &[], "");
    respond_meet(meet, INITIALIZE, &string_field(1, SPACE), TOKEN, &[], "");
    let mut assignment = string_field(1, SPACE);
    let mut resources = Vec::new();
    part(&mut resources, 1, &string_field(1, ROOM));
    resources.extend(string_field(3, PERSON));
    part(&mut assignment, 5, &resources);
    respond_meet(meet, ASSIGN, &assignment, TOKEN, &[], "");

    let mut raise = string_field(1, SPACE);
    part(&mut raise, 2, &[]);
    let mut foreign = string_field(1, HAND);
    foreign.extend(string_field(4, FOREIGN));
    respond_meet(meet, RAISE, &raise, TOKEN, &foreign, "");
    let mut raised = string_field(1, HAND);
    raised.extend(string_field(4, MAIN));
    respond_meet(meet, RAISE, &raise, TOKEN, &raised, "");
    respond_meet(
        meet,
        SYNC,
        &request,
        TOKEN,
        &full_collection(10, 47, &[&raised]),
        "",
    );
    respond_meet(meet, LOWER, &string_field(1, HAND), TOKEN, &[], "");
    respond_meet(
        meet,
        SYNC,
        &request,
        TOKEN,
        &full_collection(10, 48, &[]),
        "",
    );
    respond_meet(
        meet,
        SYNC,
        &request,
        TOKEN,
        &full_collection(10, 47, &[&raised]),
        "",
    );
}

fn selectors() -> Vec<u8> {
    let mut body = string_field(1, SPACE);
    for tag in 2..=11 {
        part(&mut body, tag, &[]);
    }
    body
}

fn snapshot() -> Vec<u8> {
    let mut host = device_body(MAIN, 1, 0, 1, None);
    number(&mut host, 46, 1);
    let mut setting = string_field(1, SPACE);
    let mut info = Vec::new();
    part(&mut info, 11, b"\x38\x01\x58\x01");
    part(&mut setting, 6, &info);
    let mut poll = string_field(1, POLL);
    number(&mut poll, 3, 2);
    let mut question = string_field(1, "Proceed?");
    part(&mut question, 2, &string_field(1, "yes"));
    part(&mut question, 2, &string_field(1, "no"));
    let mut poll_item = Vec::new();
    part(&mut poll_item, 1, &question);
    part(&mut poll, 4, &poll_item);
    let mut breakout = Vec::new();
    part(&mut breakout, 4, &string_field(1, ROOM));

    [
        full_collection(1, 46, &[&setting]),
        full_collection(2, 46, &[&host]),
        full_collection(4, 46, &[&poll]),
        full_collection(5, 46, &[&string_field(1, "pollSeries/current")]),
        full_collection(6, 46, &[&self::question(true)]),
        full_collection(7, 46, &[&string_field(1, "questionSeries/current")]),
        full_collection(8, 46, &[&breakout]),
        full_collection(9, 46, &[&string_field(1, PERSON)]),
        full_collection(10, 46, &[]),
    ]
    .concat()
}

fn question(answer: bool) -> Vec<u8> {
    let mut body = string_field(1, QUESTION);
    number(&mut body, 6, 1);
    if answer {
        number(&mut body, 7, 1);
    }
    part(&mut body, 112, b"retained");
    body
}
