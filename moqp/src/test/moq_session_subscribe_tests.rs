use std::time::Duration;

use bytes::Bytes;
use rstest::rstest;

use super::moq_session_test_common::*;
use super::{hex, is_api_error};
use crate::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{
    ControlMessage, Goaway, PublishDone, PublishNamespaceOk, PublishOk, PublishRequest,
    PublishStateNotify, RequestError, RequestUpdate, RequestUpdateOk, Setup, SubscribeOk,
    SubscribeRequest,
};
use crate::parameter::{AuthToken, FillParameters, RequestUpdateParameters, SubscribeParameters};
use crate::property::{PropertyValue, encode_properties};
use crate::session::peer_streams::MAX_EARLY_STREAMS;
use crate::session::request_stream::MAX_UNREAD_REQUEST_BYTES;
use crate::settings::MoQSettings;
use crate::transport::{
    FlowControlState, StreamId, TransportAction, TransportInput, TransportType,
};
use crate::{Command, Error, Event, RequestId, Role, Version, property};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

/// As a peer would answer a SUBSCRIBE.
fn answer(version: Version, frame: Frame) -> Bytes {
    encoded_on(version, FrameType::Subscribe, false, frame)
}

fn ok_frame(track_alias: u64) -> Frame {
    Frame::SubscribeOk {
        track_alias,
        subscribe_ok: SubscribeOk::default(),
    }
}

/// A session that has sent one SUBSCRIBE, on this stream.
fn subscribing(version: Version) -> (Solo, StreamId) {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.control(Local(0), subscribe_to("a")).unwrap();
    let stream_id = created(&solo.take_actions());
    (solo, stream_id)
}

// ---------------------------------------------------------------------------
// In every order

/// Data may be faster than SUBSCRIBE_OK, and PUBLISH_DONE than the data.
#[rstest]
fn a_subscription_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] subscriber: Role,
) {
    let publisher = other(subscriber);
    let orders = for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.hold_acknowledgements = true;
        pair.control(subscriber, Local(0), subscribe_to("a"))
            .unwrap();
        pair.run(&mut Choices::default());
        let request = control(Peer(0), subscribe_to("a"));
        assert_eq!(pair.take_events(publisher), [request]);

        let now = pair.now;
        pair.control(publisher, Peer(0), subscribe_ok()).unwrap();
        for item in [
            begin(A, 0),
            object(A, 0, 0, 5, now),
            payload(A, b"he"),
            payload(A, b"llo"),
            object(A, 0, 1, 0, now),
            end_of_subgroup(A),
            begin(B, 1),
            object(B, 1, 0, 1, now),
            payload(B, b"x"),
            end_of_subgroup(B),
            datagram(2, 0, "y", now),
            track_ended(),
        ] {
            pair.write(publisher, Peer(0), item).unwrap();
        }
        pair.run(choices);
        let events = pair.take_events(subscriber);
        assert_eq!(events, [control(Local(0), subscribe_ok())]);
        let received = pair.received(subscriber, Local(0));
        let streams = ["group 0: 0/5 hello 1/0 end", "group 1: 0/1 x end"];
        let expected = Received::new(&streams, &["2/0 y"]);
        // A datagram that comes behind PUBLISH_DONE is lost.
        if received.datagrams.is_empty() {
            let expected = Received::new(&streams, &[]).done(Done::TRACK_ENDED);
            assert_eq!(received, expected);
        } else {
            assert_eq!(received, expected.done(Done::TRACK_ENDED));
        }
        pair.assert_clean();
    });
    assert!(orders > 20, "{orders}");
}

#[rstest]
fn a_rejected_subscription(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] subscriber: Role,
) {
    let publisher = other(subscriber);
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(subscriber, Local(7), subscribe_to("a"))
            .unwrap();
        while pair.step(choices) {
            if !pair.take_events(publisher).is_empty() {
                let error = refused(RequestErrorCode::DOES_NOT_EXIST);
                pair.control(publisher, Peer(0), error).unwrap();
            }
        }
        let events = pair.take_events(subscriber);
        let expected = refused(RequestErrorCode::DOES_NOT_EXIST);
        assert_eq!(events, [control(Local(7), expected)]);
        pair.assert_clean();
        // The name is free again.
        pair.control(subscriber, Local(7), subscribe_to("a"))
            .unwrap();
    });
}

/// Our Cancel and the peer's answer may cross, at every point.
#[rstest]
fn cancelling_a_subscription_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] accepted: bool,
) {
    let mut seen = [false; 3];
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.hold_acknowledgements = true;
        pair.control(Client, Local(0), subscribe_to("a")).unwrap();
        let mut open = true;
        let mut answered = false;
        loop {
            if open && choices.next(2) == 1 {
                open = false;
                pair.cancel(Client, Local(0)).unwrap();
                assert!(matches!(
                    pair.cancel(Client, Local(0)),
                    Err(Error::UnknownId)
                ));
            }
            if !pair.step(choices) {
                break;
            }
            let now = pair.now;
            for event in pair.take_events(Server) {
                match event {
                    Event::Control { .. } if accepted => {
                        answered = true;
                        pair.control(Server, Peer(0), subscribe_ok()).unwrap();
                        pair.write(Server, Peer(0), begin(A, 0)).unwrap();
                        let object = object(A, 0, 0, 3, now);
                        pair.write(Server, Peer(0), object).unwrap();
                    }
                    Event::Control { .. } => {
                        answered = true;
                        let error = refused(RequestErrorCode::UNAUTHORIZED);
                        pair.control(Server, Peer(0), error).unwrap();
                    }
                    _ => {}
                }
            }
            if !pair.take_events(Client).is_empty() && !accepted {
                assert!(open, "an answer after the end");
                open = false;
                seen[2] = true;
            }
        }
        if open {
            if accepted {
                pair.cancel(Client, Local(0)).unwrap();
                pair.run(&mut Choices::default());
            } else {
                panic!("the REQUEST_ERROR got lost");
            }
        }
        seen[usize::from(answered)] = true;
        // If SUBSCRIBE_OK came too late, nobody knows whose data this is.
        pair.wait(MoQSettings::default().unknown_alias_timeout);
        pair.run(&mut Choices::default());
        pair.assert_clean();
    });
    assert_eq!(seen, [true, true, !accepted]);
}

/// The peer cancels while the application thinks about the answer.
#[rstest]
fn an_answer_that_comes_too_late(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    pair.run(&mut Choices::default());
    pair.cancel(Client, Local(0)).unwrap();
    pair.run(&mut Choices::default());
    let cancel = Event::Cancel {
        request_id: Peer(0),
        code: Some(CANCELLED),
    };
    let events = pair.take_events(Server);
    assert_eq!(events, [control(Peer(0), subscribe_to("a")), cancel]);
    for message in [subscribe_ok(), refused(RequestErrorCode::TIMEOUT)] {
        let result = pair.control(Server, Peer(0), message);
        assert_eq!(result, Err(Error::UnknownId));
    }
    let result = pair.write(Server, Peer(0), begin(A, 0));
    assert_eq!(result, Err(Error::UnknownId));
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// Making requests

#[rstest]
fn requests_wait_for_credit(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        bidi_credit: [0, 0],
        ..Options::default()
    };
    let mut pair = Pair::connected(version, options);
    for (id, name) in (0..).zip(["a", "b", "c"]) {
        pair.control(Client, Local(id), subscribe_to(name)).unwrap();
    }
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), []);
    // This one is never sent, so its Request ID is missing. That is allowed.
    pair.cancel(Client, Local(1)).unwrap();
    pair.give_bidi_credit(Client, 1);
    pair.run(&mut Choices::default());
    assert_eq!(
        pair.take_events(Server),
        [control(Peer(0), subscribe_to("a"))]
    );
    pair.give_bidi_credit(Client, 1);
    pair.run(&mut Choices::default());
    assert_eq!(
        pair.take_events(Server),
        [control(Peer(1), subscribe_to("c"))]
    );
}

/// CTL-6: nothing in it depends on the peer's SETUP, so it does not wait.
#[rstest]
fn a_request_right_after_our_setup(#[values(Draft18, Draft22)] version: Version) {
    let orders = for_every_order(|choices| {
        let mut pair = Pair::new(version, Options::default());
        pair.hold_acknowledgements = true;
        pair.control(Client, Local(0), subscribe_to("a")).unwrap();
        while pair.step(choices) {
            let events = pair.take_events(Server);
            if events
                .iter()
                .any(|event| matches!(event, Event::Control { .. }))
            {
                // This may arrive before our SETUP.
                pair.control(Server, Peer(0), subscribe_ok()).unwrap();
            }
        }
        let events = pair.take_events(Client);
        assert!(matches!(events[0], Event::Setup(_)));
        assert_eq!(events[1..], [control(Local(0), subscribe_ok())]);
    });
    assert!(orders > 1);
}

/// Nothing goes before the control stream.
#[rstest]
fn requests_wait_for_the_control_stream(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        uni_credit: [0, 1],
        ..Options::default()
    };
    let mut pair = Pair::new(version, options);
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    pair.run(&mut Choices::default());
    // Had it been sent, it would wait here.
    assert_eq!(pair.streams_of(Client), 0);
    pair.give_credit(Client, 1);
    assert_eq!(pair.streams_of(Client), 2);
    pair.run(&mut Choices::default());
    let events = pair.take_events(Server);
    assert_eq!(events[1..], [control(Peer(0), subscribe_to("a"))]);
}

/// Answers may be faster than the peer's SETUP, but only so many.
#[rstest]
fn early_answers_have_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Client);
    let count = MAX_EARLY_STREAMS as u64 + 1;
    solo.end.bidi_credit = count;
    let credit = TransportInput::BidiStreamCredit { additional: count };
    solo.input(credit);
    for id in 0..count {
        solo.take_actions();
        let name = format!("track {id}");
        solo.control(Local(id), subscribe_to(&name)).unwrap();
        let stream_id = created(&solo.actions);
        assert_eq!(solo.end.events, []);
        solo.data(stream_id, &answer(version, ok_frame(id)), false);
    }
    let code = rejected_with(&solo.end.events, Local(count - 1));
    assert_eq!(code, RequestErrorCode::EXCESSIVE_LOAD);
    solo.uni(
        CONTROL,
        &encoded(version, Frame::Setup(Setup::default())),
        false,
    );
    assert_eq!(solo.end.events.len() as u64, 1 + 1 + (count - 1));
    solo.assert_open();
}

#[rstest]
fn mistakes_of_the_application(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let result = pair.control(Client, Peer(0), subscribe_to("a"));
    assert!(is_api_error(&result.unwrap_err()));
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    let result = pair.control(Client, Local(0), subscribe_to("b"));
    assert_eq!(result, Err(Error::IdInUse));

    let not_supported = |pair: &mut Pair, change: &dyn Fn(&mut SubscribeParameters)| {
        let mut subscribe = SubscribeRequest::new(track("c"));
        change(&mut subscribe.params);
        let result = pair.control(Client, Local(1), Message::Subscribe(subscribe));
        assert!(matches!(result, Err(Error::NotSupported(_))), "{result:?}");
    };
    if version == Draft18 {
        not_supported(&mut pair, &|params| {
            params.fill = Some(FillParameters::default());
            params.forward = Some(false);
        });
    }
    not_supported(&mut pair, &|params| {
        params.auth_tokens = vec![AuthToken::UseAlias { alias: 1 }];
    });

    pair.run(&mut Choices::default());
    // The answer has to fit, and comes once.
    for message in [
        Message::PublishOk(PublishOk::default()),
        Message::RequestUpdateOk(RequestUpdateOk::default()),
        Message::PublishNamespaceOk(PublishNamespaceOk::default()),
    ] {
        assert!(pair.control(Server, Peer(0), message).is_err());
    }
    let result = pair.control(Server, Peer(9), subscribe_ok());
    assert_eq!(result, Err(Error::UnknownId));
    let result = pair.write(Server, Peer(0), begin(A, 0));
    assert!(is_api_error(&result.unwrap_err()), "not accepted yet");
    pair.control(Server, Peer(0), subscribe_ok()).unwrap();
    let result = pair.control(Server, Peer(0), subscribe_ok());
    assert!(is_api_error(&result.unwrap_err()));
    let result = pair.control(Server, Peer(0), refused(RequestErrorCode::TIMEOUT));
    assert!(is_api_error(&result.unwrap_err()));
    pair.run(&mut Choices::default());
    // The subscriber cannot answer itself, nor send data.
    let result = pair.control(Client, Local(0), subscribe_ok());
    assert!(is_api_error(&result.unwrap_err()));
    let result = pair.write(Client, Local(0), begin(A, 0));
    assert!(is_api_error(&result.unwrap_err()));
    let notify = Message::PublishStateNotify(PublishStateNotify::default());
    let result = pair.control(Client, Local(0), notify);
    assert!(is_api_error(&result.unwrap_err()));
    // Only the subscriber has data that it could pause.
    let state = FlowControlState::Blocked;
    let request_id = Peer(0);
    let result = pair.command(Server, Command::FlowControl { request_id, state });
    assert!(is_api_error(&result.unwrap_err()));
    let request_id = Local(0);
    let result = pair.command(
        Client,
        Command::Cancel {
            request_id,
            code: None,
        },
    );
    assert!(is_api_error(&result.unwrap_err()));
    assert_eq!(pair.end(Client).close, None);
    assert_eq!(pair.end(Server).close, None);
}

/// 18, 5.1: one subscription for each track and role.
#[rstest]
fn a_second_subscription_to_a_track(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    let result = pair.control(Client, Local(1), subscribe_to("a"));
    // The other role is not concerned.
    pair.control(Server, Local(0), subscribe_to("a")).unwrap();
    pair.run(&mut Choices::default());
    if version == Draft18 {
        assert!(matches!(result, Err(Error::NotSupported(_))));
        let mut solo = Solo::connected(version, Server);
        solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
        solo.bidi(StreamId::Peer(2), &raw_subscribe(version, 2), false);
        let code = solo.refused_with(StreamId::Peer(2), FrameType::Subscribe);
        assert_eq!(code, RequestErrorCode::DUPLICATE_SUBSCRIPTION);
        assert_eq!(solo.end.events.len(), 2, "SETUP and the first one");
        solo.assert_open();
    } else {
        assert_eq!(result, Ok(()));
        assert_eq!(pair.take_events(Server).len(), 2);
    }
}

// ---------------------------------------------------------------------------
// What the peer does wrong

/// The session is the subscriber, and the publisher says something else.
#[rstest]
fn wrong_answers(#[values(Draft18, Draft22)] version: Version) {
    let ok = || answer(version, ok_frame(7));
    let done = || {
        let publish_done = PublishDone::new(Done::TRACK_ENDED, "");
        let frame = Frame::PublishDone {
            stream_count: Some(1), // So it is not over yet.
            publish_done,
        };
        answer(version, frame)
    };
    let update = || {
        let params = RequestUpdateParameters::default();
        let frame = Frame::RequestUpdate {
            request_id: 1,
            params,
        };
        encoded_on(version, FrameType::Subscribe, true, frame)
    };
    let error = || {
        let error = RequestError::new(RequestErrorCode::TIMEOUT, "");
        answer(version, Frame::RequestError(error))
    };
    let update_ok = || {
        let frame = Frame::RequestUpdateOk(RequestUpdateOk::default());
        encoded_on(version, FrameType::Subscribe, true, frame)
    };
    let cases: [(&str, Vec<Bytes>); 8] = [
        ("two answers", vec![ok(), ok()]),
        ("an error behind the answer", vec![ok(), error()]),
        ("PUBLISH_DONE without an answer", vec![done()]),
        ("a message behind PUBLISH_DONE", vec![ok(), done(), done()]),
        ("REQUEST_UPDATE from the publisher", vec![ok(), update()]),
        ("REQUEST_OK without an update", vec![ok(), update_ok()]),
        ("a request", vec![raw_subscribe(version, 1)]),
        ("a part of a message", vec![ok().slice(..2)]),
    ];
    for (name, messages) in cases {
        let (mut solo, stream_id) = subscribing(version);
        let count = messages.len();
        for (index, message) in messages.iter().enumerate() {
            solo.assert_open();
            solo.data(stream_id, message, index + 1 == count);
        }
        assert!(solo.end.close.is_some(), "{name}");
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION, "{name}");
    }
}

/// UNK-2: only the code itself is unknown.
#[rstest]
fn unknown_codes_do_not_close_the_session(#[values(Draft18, Draft22)] version: Version) {
    let (mut solo, stream_id) = subscribing(version);
    let code = RequestErrorCode::new(0x3FFF);
    let error = Frame::RequestError(RequestError::new(code, "?"));
    solo.end.events.clear();
    solo.data(stream_id, &answer(version, error), true);
    assert_eq!(rejected_with(&solo.end.events, Local(0)), code);
    assert_eq!(solo.written(stream_id), (Bytes::new(), true));
    solo.assert_open();

    let (mut solo, stream_id) = subscribing(version);
    let code = PublishDoneStatusCode::new(0x3FFF);
    solo.data(stream_id, &answer(version, ok_frame(7)), false);
    let frame = Frame::PublishDone {
        stream_count: Some(0),
        publish_done: PublishDone::new(code, "?"),
    };
    solo.data(stream_id, &answer(version, frame), true);
    let received = Received::of(&solo.end.data, Local(0));
    assert_eq!(received, Received::default().done(code));
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// A stream that ends without the messages that it needs is a failed request.
#[rstest]
fn a_stream_that_ends_too_early(#[values(Draft18, Draft22)] version: Version) {
    for by_reset in [false, true] {
        let end = |solo: &mut Solo, stream_id| {
            if by_reset {
                let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
                solo.input(TransportInput::ResetStream { stream_id, code });
            } else {
                solo.data(stream_id, &[], true);
            }
        };
        let (mut solo, stream_id) = subscribing(version);
        solo.end.events.clear();
        end(&mut solo, stream_id);
        let code = rejected_with(&solo.end.events, Local(0));
        let expected = match by_reset {
            true => RequestErrorCode::EXCESSIVE_LOAD,
            false => RequestErrorCode::INTERNAL_ERROR,
        };
        assert_eq!(code, expected);
        assert!(matches!(
            solo.actions.last(),
            Some(TransportAction::ResetStream { .. })
        ));

        // With a data stream that is open.
        let (mut solo, stream_id) = subscribing(version);
        solo.data(stream_id, &answer(version, ok_frame(7)), false);
        solo.uni(StreamId::Peer(5), &subgroup(), false);
        solo.take_actions();
        end(&mut solo, stream_id);
        let code = if by_reset { 9 } else { 0 };
        let done = match by_reset {
            true => Done::EXCESSIVE_LOAD,
            false => Done::INTERNAL_ERROR,
        };
        let received = Received::of(&solo.end.data, Local(0));
        let stream = received.streams[0].clone();
        assert!(
            stream.starts_with("group 0: 0/1 a reset "),
            "{stream}, {code}"
        );
        assert_eq!(received.done, Some(done));
        assert!(solo.actions.iter().any(|action| matches!(
            action,
            TransportAction::StopSending {
                stream_id: StreamId::Peer(5),
                ..
            }
        )));
        solo.assert_open();
        assert_eq!(solo.end.session.leftovers(), []);
    }
}

/// STOP_SENDING ends our half. What the publisher still sends does count.
#[rstest]
fn a_publisher_that_stops_reading(#[values(Draft18, Draft22)] version: Version) {
    let (mut solo, stream_id) = subscribing(version);
    let code = CANCELLED;
    solo.input(TransportInput::StopSending { stream_id, code });
    let reset = TransportAction::ResetStream { stream_id, code };
    assert_eq!(solo.take_actions(), [reset]);
    solo.end.events.clear();
    solo.data(stream_id, &answer(version, ok_frame(7)), false);
    assert_eq!(solo.end.events, [control(Local(0), subscribe_ok())]);
    // Nothing can be written any more.
    let update = RequestUpdate::new(Local(0), RequestUpdateParameters::default());
    let result = solo.control(Local(1), Message::RequestUpdate(update));
    assert!(is_api_error(&result.unwrap_err()));
    solo.command(Command::Cancel {
        request_id: Local(0),
        code: Some(code),
    })
    .unwrap();
    let stop = TransportAction::StopSending { stream_id, code };
    assert_eq!(solo.take_actions(), [stop]);
}

/// What a session refuses without asking.
#[rstest]
fn requests_that_are_refused(#[values(Draft18, Draft22)] version: Version) {
    // GOA-9: a session that is ending takes no more.
    let mut solo = Solo::connected(version, Server);
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    solo.command(Command::Goaway(Goaway::default())).unwrap();
    for (id, request) in [
        (2, FrameType::Subscribe),
        (3, FrameType::Publish),
        (4, FrameType::SubscribeNamespace),
    ] {
        let request_id = 2 * (id - 1);
        let data = match request {
            FrameType::Subscribe => raw_subscribe(version, request_id),
            FrameType::Publish => raw_publish(version, request_id, 7),
            _ => refused_request(version, request_id),
        };
        solo.bidi(StreamId::Peer(id), &data, false);
        let code = solo.refused_with(StreamId::Peer(id), request);
        assert_eq!(code, RequestErrorCode::GOING_AWAY);
    }
    // The first one was there before.
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.assert_open();
}

/// RID-1 and RID-2.
#[rstest]
fn request_ids_of_the_peer(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] role: Role,
) {
    let first = peer_id(role);
    // In any order, and some may be missing.
    let mut solo = Solo::connected(version, role);
    for (stream, id) in (1..).zip([4, 0, 10, 2]) {
        let data = refused_request(version, first + id);
        solo.bidi(StreamId::Peer(stream), &data, true);
    }
    solo.assert_open();
    // Twice, or with the wrong parity.
    for id in [first + 4, 1 - first] {
        let mut solo = Solo::connected(version, role);
        solo.bidi(
            StreamId::Peer(1),
            &refused_request(version, first + 4),
            true,
        );
        solo.assert_open();
        let data = raw_subscribe(version, id);
        solo.bidi(StreamId::Peer(2), &data, true);
        assert_eq!(solo.closed_with(), Code::INVALID_REQUEST_ID);
    }
}

#[rstest]
fn our_request_ids(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] role: Role,
) {
    let mut solo = Solo::connected(version, role);
    solo.give_credit();
    for (id, name) in (0..).zip(["a", "b", "c"]) {
        solo.take_actions();
        solo.control(Local(id), subscribe_to(name)).unwrap();
        let stream_id = created(&solo.actions);
        let frames = solo.sent_frames(stream_id, StreamContext::None);
        let [Frame::Subscribe { request_id, .. }] = frames[..] else {
            panic!("{frames:?}");
        };
        assert_eq!(request_id, 2 * id + index(role) as u64);
    }
}

/// 8.9: we have no cache, so the peer cannot use it.
#[rstest]
fn tokens_that_need_a_cache(#[values(Draft18, Draft22)] version: Version) {
    let register = AuthToken::Register {
        alias: 1,
        token_type: 0,
        token_value: hex("'x"),
    };
    let cases = [
        (register, Some(Code::AUTH_TOKEN_CACHE_OVERFLOW)),
        (
            AuthToken::UseAlias { alias: 1 },
            Some(Code::UNKNOWN_AUTH_TOKEN_ALIAS),
        ),
        (
            AuthToken::Delete { alias: 1 },
            Some(Code::UNKNOWN_AUTH_TOKEN_ALIAS),
        ),
        (
            AuthToken::UseValue {
                token_type: 0,
                token_value: hex("'x"),
            },
            None,
        ),
    ];
    for (token, code) in cases {
        let mut solo = Solo::connected(version, Server);
        let subscribe = SubscribeRequest::new(track("a"))
            .with_params(SubscribeParameters::default().with_auth_tokens(vec![token]));
        let frame = Frame::Subscribe {
            request_id: 0,
            subscribe,
        };
        solo.bidi(StreamId::Peer(1), &encoded(version, frame), false);
        match code {
            Some(code) => assert_eq!(solo.closed_with(), code),
            None => solo.assert_open(),
        }
    }
}

/// 3.7: a track that we do not understand is of no use.
#[rstest]
fn track_properties_that_we_do_not_know(#[values(Draft18, Draft22)] version: Version) {
    let ok = |extensions| {
        let subscribe_ok = SubscribeOk::default().with_extensions(extensions);
        let frame = Frame::SubscribeOk {
            track_alias: 7,
            subscribe_ok,
        };
        answer(version, frame)
    };
    // 0x4000 is the first mandatory one.
    let unknown = encode_properties([(0x4000, PropertyValue::Integer(1))]).unwrap();
    let immutable = (
        property::IMMUTABLE_PROPERTIES,
        PropertyValue::Bytes(Bytes::new()),
    );
    let malformed = encode_properties([immutable.clone(), immutable]).unwrap();
    for (extensions, code) in [
        (unknown, RequestErrorCode::UNSUPPORTED_EXTENSION),
        (malformed, RequestErrorCode::MALFORMED_TRACK),
    ] {
        let (mut solo, stream_id) = subscribing(version);
        // It is here already, and not wanted.
        solo.uni(StreamId::Peer(5), &subgroup(), false);
        solo.end.events.clear();
        solo.take_actions();
        solo.data(stream_id, &ok(extensions), false);
        assert_eq!(rejected_with(&solo.end.events, Local(0)), code);
        let code = CANCELLED;
        let actions = solo.take_actions();
        for action in [
            TransportAction::StopSending {
                stream_id: StreamId::Peer(5),
                code,
            },
            TransportAction::ResetStream { stream_id, code },
            TransportAction::StopSending { stream_id, code },
        ] {
            assert!(actions.contains(&action), "{actions:?}");
        }
        assert_eq!(solo.end.data, []);
        solo.assert_open();
        assert_eq!(solo.end.session.leftovers(), []);
    }
}

/// While the application thinks, the peer may write a lot.
#[rstest]
fn messages_behind_a_request_have_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    let stream_id = StreamId::Peer(1);
    let request = raw_subscribe(version, 0);
    solo.bidi(stream_id, &request, false);
    solo.data(stream_id, &vec![0; MAX_UNREAD_REQUEST_BYTES - 1], false);
    assert_eq!(solo.actions, []);
    solo.data(stream_id, &[0], false);
    let readable = |enabled| TransportAction::SetReadable { stream_id, enabled };
    assert_eq!(solo.take_actions(), [readable(false)]);
    // It was nonsense, but nobody knew. The rejection makes room for more.
    solo.control(Peer(0), refused(RequestErrorCode::TIMEOUT))
        .unwrap();
    assert!(solo.actions.contains(&readable(true)));
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// The end of the session

/// Every request has its end before `Closed`. `Invariants` checks that.
#[rstest]
fn the_session_ends_with_open_subscriptions(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    for (id, name) in (0..).zip(["a", "b", "c"]) {
        pair.control(Client, Local(id), subscribe_to(name)).unwrap();
    }
    pair.run(&mut Choices::default());
    // `a` has open streams, `b` has seen PUBLISH_DONE, `c` waits for an answer.
    let now = pair.now;
    for id in [0, 1] {
        pair.control(Server, Peer(id), subscribe_ok()).unwrap();
        pair.write(Server, Peer(id), begin(A, 0)).unwrap();
        pair.write(Server, Peer(id), object(A, 0, 0, 0, now))
            .unwrap();
    }
    pair.write(Server, Peer(1), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    pair.take_events(Client);
    pair.take_events(Server);
    let close = Command::Close {
        code: Code::INTERNAL_ERROR,
        reason: String::new(),
    };
    pair.command(Server, close).unwrap();
    pair.run(&mut Choices::default());
    let code = ResetStreamErrorCode::SESSION_CLOSED;
    let closed = |by_peer| Event::Closed {
        code: Code::INTERNAL_ERROR,
        by_peer,
    };
    let cancelled = |id| Event::DeliveryCancelled {
        request_id: Peer(id),
        data_stream_id: A,
        code,
    };
    let cancel = |id| Event::Cancel {
        request_id: Peer(id),
        code: Some(code),
    };
    let events = [
        cancelled(0),
        cancel(0),
        cancelled(1),
        cancel(2),
        closed(false),
    ];
    assert_eq!(pair.take_events(Server), events);
    let events = pair.take_events(Client);
    let code = rejected_with(&events[..1], Local(2));
    assert_eq!(code, RequestErrorCode::INTERNAL_ERROR);
    assert_eq!(events[1..], [closed(true)]);
    for id in [0, 1] {
        let received = pair.received(Client, Local(id));
        assert_eq!(received.done, Some(Done::INTERNAL_ERROR));
        assert!(received.streams[0].contains("reset"), "{received:?}");
    }
    let result = pair.control(Client, Local(5), subscribe_to("x"));
    assert_eq!(result, Err(Error::Closed));
    for end in &pair.ends {
        assert_eq!(end.session.leftovers(), []);
    }
}

/// `Drain` waits for the subscriptions, and for the last of their bytes.
#[rstest]
fn a_session_drains_when_the_track_ends(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    pair.command(Server, Command::Drain).unwrap();
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 0, now))
        .unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Server).close, None);
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    assert_eq!(pair.end(Server).close, None);
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Server).closed(), Some((Code::NO_ERROR, false)));
    let expected = Received::new(&["group 0: 0/0 end"], &[]);
    let received = pair.received(Client, Local(0));
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
    assert_eq!(
        MoQSettings::default().unknown_alias_timeout,
        Duration::from_secs(2)
    );
}

/// CTL-4: a peer that has not finished its setup may refuse our streams.
#[rstest]
fn a_peer_that_resets_early_streams(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::new(version, Client);
    solo.give_credit();
    solo.take_actions();
    solo.control(Local(0), subscribe_to("a")).unwrap();
    let stream_id = created(&solo.actions);
    let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
    solo.input(TransportInput::StopSending { stream_id, code });
    solo.input(TransportInput::ResetStream { stream_id, code });
    let code = rejected_with(&solo.end.events, Local(0));
    assert_eq!(code, RequestErrorCode::EXCESSIVE_LOAD);

    // Data of a PUBLISH too.
    let publish = Message::Publish(PublishRequest::new(track("b")));
    solo.control(Local(1), publish).unwrap();
    solo.take_actions();
    solo.end.events.clear();
    solo.write(Local(1), begin(A, 0)).unwrap();
    let TransportAction::CreateUniStream { stream_id, .. } = solo.actions[0] else {
        panic!("{:?}", solo.actions);
    };
    let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
    solo.input(TransportInput::StopSending { stream_id, code });
    let cancelled = Event::DeliveryCancelled {
        request_id: Local(1),
        data_stream_id: A,
        code,
    };
    assert_eq!(solo.end.events.last(), Some(&cancelled));
    solo.assert_open();
}

/// Data that was on its way when the subscription ended: nobody waits for its alias, however long
/// that could take.
#[rstest]
fn late_data_with_the_longest_timeout(#[values(Draft18, Draft22)] version: Version) {
    let settings = MoQSettings::default().with_unknown_alias_timeout(Duration::MAX);
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.give_credit();
    solo.take_actions();
    solo.control(Local(0), subscribe_to("a")).unwrap();
    let stream_id = created(&solo.actions);
    solo.data(stream_id, &answer(version, ok_frame(7)), false);
    let cancel = Command::Cancel {
        request_id: Local(0),
        code: Some(CANCELLED),
    };
    solo.command(cancel).unwrap();
    solo.uni(StreamId::Peer(100), &subgroup(), false);
    assert!(solo.actions.contains(&stop(100)), "{:?}", solo.actions);
    solo.assert_open();
}
