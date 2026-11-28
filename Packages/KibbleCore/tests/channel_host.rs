#![cfg(feature = "provider-host")]

#[path = "channel_host/http.rs"]
mod http;

use kibble_core::{
    channel::{Failure, Phase},
    channel_host::{Action, Channel, HttpRequest, ResponseMode, Step, Termination, Ticket},
};

fn sent(step: Step, expected: ResponseMode) -> (Ticket, HttpRequest) {
    match step.action {
        Some(Action::Send {
            ticket,
            response,
            request,
        }) => {
            assert_eq!(response, expected);
            (ticket, request)
        }
        _ => panic!("expected an HTTP send"),
    }
}

fn reading(step: Step, expected: Ticket, is_resumed: bool) {
    match step.action {
        Some(Action::Read { stream, resumed }) => {
            assert_eq!(stream, expected);
            assert_eq!(resumed, is_resumed);
        }
        _ => panic!("expected a body read"),
    }
}

fn handshake(channel: &mut Channel) -> Ticket {
    let (register, _) = sent(channel.connect(), ResponseMode::Registration);
    let (stream, _) = sent(channel.registered(register, "zx"), ResponseMode::OpenStream);
    stream
}

fn listen(channel: &mut Channel) -> Ticket {
    let stream = handshake(channel);
    let (ping, _) = sent(
        channel.opened(stream, 200, Some(br#"[[0,["c","sid"]]]"#)),
        ResponseMode::InitialPing,
    );
    reading(channel.ping_accepted(ping), stream, false);
    stream
}

fn frame(payload: &str) -> Vec<u8> {
    format!("{}\n{payload}", payload.encode_utf16().count()).into_bytes()
}

#[test]
fn the_retry_wait_retires_the_failed_ping_and_its_held_body() {
    let mut channel = Channel::new(10);
    let first = handshake(&mut channel);
    let (ping, request) = sent(
        channel.opened(first, 200, Some(br#"[[0,["c","before"]]]"#)),
        ResponseMode::InitialPing,
    );
    assert_eq!(request.query, "VER=8&RID=12&t=1&SID=before&AID=0");
    assert!(channel.activity(false).is_none());
    assert!(
        channel
            .receive(first, &frame("[[9,[]]]"), |_| panic!("body held for ping"))
            .action
            .is_none()
    );
    let dropped = channel.failed(ping, true);
    assert_eq!(dropped.retire_stream, Some(first));
    assert_eq!(dropped.retire_pending, Some(ping));
    let Some(Action::Retry {
        ticket,
        attempt: 1,
        failure: Failure::Offline,
        await_network: true,
    }) = dropped.action
    else {
        panic!("expected a network wait");
    };
    assert!(channel.ping_accepted(ping).action.is_none());
    assert!(channel.failed(first, false).action.is_none());
    let (register, _) = sent(channel.retry(ticket), ResponseMode::Registration);
    assert!(channel.retry(ticket).action.is_none());
    let (next, _) = sent(
        channel.registered(register, "again"),
        ResponseMode::OpenStream,
    );
    let (ping, _) = sent(
        channel.opened(next, 200, Some(br#"[[0,["c","after"]]]"#)),
        ResponseMode::InitialPing,
    );
    reading(channel.ping_accepted(ping), next, true);
    assert_eq!(channel.state().attempt, 1);
    let reopen = channel.ended(next, "for-reopen");
    assert_eq!(reopen.retire_stream, Some(next));
    let (_, request) = sent(reopen, ResponseMode::OpenStream);
    assert!(request.query.ends_with("&CI=0&TYPE=xmlhttp&AID=0"));
    assert_eq!(channel.state().attempt, 0);
}

#[test]
fn a_valid_read_hands_off_only_the_prefix_and_preserves_raw_payload_bytes() {
    let mut channel = Channel::new(10);
    let stream = listen(&mut channel);
    let payload =
        r#"[[7.0,{"note":"𝄞", "exact":9007199254740993,}],[2,[]],[99,["cl\u006fse",]],[100,[]],]"#;
    let data = frame(payload);
    let unicode = data.iter().position(|&byte| byte == 0xf0).unwrap();
    reading(
        channel.receive(stream, &data[..unicode + 2], |_| panic!("partial")),
        stream,
        false,
    );
    let step = channel.receive(stream, &data[unicode + 2..], |arrays| {
        assert_eq!(arrays.len(), 2);
        assert_eq!(arrays[0].aid, 7);
        assert_eq!(
            arrays[0].json,
            r#"{"note":"𝄞", "exact":9007199254740993,}"#.as_bytes()
        );
        assert_eq!(arrays[1].aid, 2);
        true
    });
    assert_eq!(step.retire_stream, Some(stream));
    assert!(matches!(
        step.action,
        Some(Action::Retry {
            failure: Failure::ServerClosed,
            await_network: false,
            ..
        })
    ));
    assert_eq!(channel.state().highest_processed_aid, 7);
    assert!(channel.ended(stream, "old").action.is_none());
}

#[test]
fn a_malformed_frame_or_rejected_commit_cannot_advance_aid() {
    let mut channel = Channel::new(10);
    let stream = listen(&mut channel);
    let mut bytes = frame("[[8,[]]]");
    bytes.extend(frame("[[9,[1e400]]]"));
    let step = channel.receive(stream, &bytes, |_| panic!("validation must be atomic"));
    assert!(matches!(
        step.action,
        Some(Action::Terminated(Termination::Channel(
            Failure::MalformedChunk
        )))
    ));
    assert_eq!(channel.state().highest_processed_aid, 0);

    let mut channel = Channel::new(10);
    let stream = listen(&mut channel);
    let step = channel.receive(stream, &frame(r#"[[8,[]],[9,["stop"]]]"#), |arrays| {
        assert_eq!(arrays.len(), 1);
        false
    });
    assert_eq!(step.retire_stream, Some(stream));
    assert!(matches!(
        step.action,
        Some(Action::Terminated(Termination::DeliveryRejected))
    ));
    assert_eq!(channel.state().highest_processed_aid, 0);
    assert!(channel.ended(stream, "retired").action.is_none());
}

#[test]
fn native_numbers_keep_the_signed_limit_and_the_existing_fractional_fallback() {
    let mut channel = Channel::new(10);
    let stream = listen(&mut channel);
    let body = frame(concat!(
        "[[9223372036854775807.0,[]],[9007199254740992.1,[]],[-9223372036854775809,[]],",
        "[9007199254740993.1000,[]],[9007199254740993.10001,[]]]"
    ));
    reading(
        channel.receive(stream, &body, |arrays| {
            assert_eq!(
                arrays.iter().map(|array| array.aid).collect::<Vec<_>>(),
                [
                    i64::MAX,
                    9_007_199_254_740_992,
                    i64::MIN,
                    9_007_199_254_740_993,
                    9_007_199_254_740_994,
                ]
            );
            true
        }),
        stream,
        false,
    );
    assert_eq!(channel.state().highest_processed_aid, i64::MAX);
}

#[test]
fn the_native_json_container_limit_counts_the_array_envelope() {
    let mut channel = Channel::new(10);
    let stream = listen(&mut channel);
    let valid = format!("[[7,{}0{}]]", "[".repeat(510), "]".repeat(510));
    reading(
        channel.receive(stream, &frame(&valid), |arrays| arrays.len() == 1),
        stream,
        false,
    );
    let excessive = format!("[[9,{}0{}]]", "[".repeat(511), "]".repeat(511));
    let result = channel.receive(stream, &frame(&excessive), |_| panic!("invalid depth"));
    assert!(matches!(
        result.action,
        Some(Action::Terminated(Termination::Channel(
            Failure::MalformedChunk
        )))
    ));
    assert_eq!(channel.state().highest_processed_aid, 7);
}

#[test]
fn same_sid_retains_aid_and_forward_offset_across_reopen() {
    let mut channel = Channel::new(10);
    let stream = handshake(&mut channel);
    let (ping, _) = sent(
        channel.opened(stream, 200, Some(br#"[[0,["c","\u00e9"]]]"#)),
        ResponseMode::InitialPing,
    );
    reading(channel.ping_accepted(ping), stream, false);
    reading(
        channel.receive(stream, &frame("[[41,[]]]"), |_| true),
        stream,
        false,
    );
    let (_, activity) = channel.activity(false).unwrap();
    assert_eq!(activity.query, "VER=8&RID=13&t=1&SID=%C3%A9&AID=41");
    assert!(activity.body.unwrap().starts_with(b"count=1&ofs=2&"));

    let (next, reopen) = sent(channel.ended(stream, "zz"), ResponseMode::OpenStream);
    assert_eq!(
        reopen.query,
        "VER=8&RID=rpc&SID=%C3%A9&t=1&zx=zz&CI=0&TYPE=xmlhttp&AID=41"
    );
    let mut foreign = Channel::new(10);
    let foreign_poll = handshake(&mut foreign);
    assert!(channel.opened(foreign_poll, 403, None).action.is_none());
    reading(
        channel.opened(next, 200, Some("[[0,[\"c\",\"e\u{301}\"]]]".as_bytes())),
        next,
        false,
    );
    assert!(
        channel
            .receive(stream, &frame("[[99,[]]]"), |_| panic!("retired"))
            .action
            .is_none()
    );
    let (_, forward) = channel.subscribe("[null,[]]").unwrap();
    assert_eq!(forward.query, "VER=8&RID=14&t=1&SID=e%CC%81&AID=41");
    assert!(forward.body.unwrap().starts_with(b"count=1&ofs=3&"));
    assert_eq!(channel.state().phase, Phase::Listening);
}
