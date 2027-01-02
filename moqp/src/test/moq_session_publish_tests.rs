use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::hex;
use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use crate::filter::LocationFilter;
use crate::framer::{Frame, FrameType};
use crate::message::{
    ControlMessage, PublishDone, PublishOk, PublishRequest, RequestUpdate, RequestUpdateOk, Setup,
};
use crate::object::TrackItem;
use crate::parameter::{
    GroupOrder, PublishOkParameters, PublishParameters, RequestUpdateParameters,
};
use crate::property::{PropertyValue, encode_properties};
use crate::settings::MoQSettings;
use crate::track::AbsoluteLocation;
use crate::transport::{StreamId, TransportAction, TransportInput, TransportType};
use crate::{Error, Event, RequestId, Role, Version, property};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

const ONE_SECOND: Duration = Duration::from_secs(1);
const GRACE: Duration = Duration::from_secs(2);

fn publish(name: &str) -> Message {
    Message::Publish(PublishRequest::new(track(name)))
}

fn publish_ok() -> Message {
    Message::PublishOk(PublishOk::default())
}

/// The client publishes `track("a")`, and the server has not answered.
fn published(version: Version, params: PublishParameters) -> Pair {
    let mut pair = Pair::connected(version, Options::default());
    let request = PublishRequest::new(track("a")).with_params(params);
    pair.control(Client, Local(0), Message::Publish(request))
        .unwrap();
    pair.run(&mut Choices::default());
    pair
}

fn publish_done_frame(stream_count: Option<u64>) -> Frame {
    Frame::PublishDone {
        stream_count,
        publish_done: PublishDone::new(Done::TRACK_ENDED, "bye"),
    }
}

/// A session that has accepted a PUBLISH with the Track Alias 7, on stream 1.
fn accepted(version: Version, settings: MoQSettings) -> Solo {
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Server, quic, Setup::default(), settings).unwrap();
    solo.uni(
        CONTROL,
        &encoded(version, Frame::Setup(Setup::default())),
        false,
    );
    solo.bidi(StreamId::Peer(1), &raw_publish(version, 0, 7), false);
    solo.control(Peer(0), publish_ok()).unwrap();
    solo.end.events.clear();
    solo.take_actions();
    solo
}

/// PUBLISH_DONE on the stream of the PUBLISH.
fn receive_done(solo: &mut Solo, stream_count: Option<u64>) {
    let frame = publish_done_frame(stream_count);
    let data = encoded_on(solo.version, FrameType::Publish, false, frame);
    solo.data(StreamId::Peer(1), &data, true);
}

/// The publisher has ended the subscription, but a stream is still to come. Whoever updates it
/// now hears that it has ended, and not that something is wrong with the update.
#[rstest]
fn an_update_after_the_end(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = accepted(version, MoQSettings::default());
    receive_done(&mut solo, Some(1));
    solo.take_actions();
    let params = RequestUpdateParameters::default().with_forward(false);
    let update = Message::RequestUpdate(RequestUpdate::new(Peer(0), params));
    assert_eq!(solo.control(Local(0), update), Err(Error::UnknownId));
    assert!(solo.take_actions().is_empty());
}

// ---------------------------------------------------------------------------
// In every order

/// The data does not wait for the answer. After an accept, all of it is there;
/// after a reject, nothing.
#[rstest]
fn publishing_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] publisher: Role,
    #[values(true, false)] accept: bool,
) {
    let subscriber = other(publisher);
    let mut late_answers = 0;
    for_random_orders(3_000, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.hold_acknowledgements = true;
        let now = pair.now;
        pair.control(publisher, Local(0), publish("a")).unwrap();
        let mut items = vec![
            begin(A, 0),
            object(A, 0, 0, 3, now),
            payload(A, b"abc"),
            datagram(1, 0, "d", now),
            begin(B, 2),
            object(B, 2, 0, 1, now),
            payload(B, b"x"),
            object(B, 2, 1, 0, now),
            end_of_subgroup(B),
            end_of_subgroup(A),
            track_ended(),
        ];
        items.reverse();
        let mut answered = false;
        let mut asked = false;
        loop {
            // The two applications act whenever they like.
            if choices.next(2) == 0
                && let Some(item) = items.pop()
            {
                // Once it is rejected, the rest is thrown away.
                let is_known = pair.write(publisher, Local(0), item).is_ok();
                assert!(is_known || !accept);
            }
            asked |= !pair.take_events(subscriber).is_empty();
            if asked && !answered && choices.next(4) == 0 {
                answered = true;
                late_answers += u32::from(items.is_empty());
                assert_eq!(pair.received(subscriber, Peer(0)), Received::default());
                let answer = if accept {
                    publish_ok()
                } else {
                    refused(RequestErrorCode::UNINTERESTED)
                };
                pair.control(subscriber, Peer(0), answer).unwrap();
            }
            if !pair.step(choices) && items.is_empty() && answered {
                break;
            }
        }
        let mut received = pair.received(subscriber, Peer(0));
        if accept {
            received.datagrams.clear(); // They have no promise.
            let streams = ["group 0: 0/3 abc end", "group 2: 0/1 x 1/0 end"];
            let expected = Received::new(&streams, &[]);
            assert_eq!(received, expected.done(Done::TRACK_ENDED));
        } else {
            assert_eq!(received, Received::default());
        }
        pair.wait(GRACE);
        pair.run(&mut Choices::default());
        pair.assert_clean();
    });
    assert!(late_answers > 20, "{late_answers}");
}

/// PUBLISH_DONE is ready long before the streams that it counts.
#[rstest]
fn publish_done_waits_for_credit(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        uni_credit: [1, 1], // For the control streams.
        bidi_credit: [0, 0],
        ..Options::default()
    };
    let mut pair = Pair::connected(version, options);
    let now = pair.now;
    pair.control(Client, Local(0), publish("a")).unwrap();
    for (stream, group) in [(A, 0), (B, 1)] {
        pair.write(Client, Local(0), begin(stream, group)).unwrap();
        let object = object(stream, group, 0, 1, now);
        pair.write(Client, Local(0), object).unwrap();
        pair.write(Client, Local(0), payload(stream, b"x")).unwrap();
        pair.write(Client, Local(0), end_of_subgroup(stream))
            .unwrap();
    }
    // It cannot wait, so it gets lost.
    pair.write(Client, Local(0), datagram(0, 9, "x", now))
        .unwrap();
    pair.write(Client, Local(0), track_ended()).unwrap();
    for item in [begin(A, 5), datagram(0, 0, "", now), track_ended()] {
        let result = pair.write(Client, Local(0), item);
        assert_eq!(result, Err(Error::UnknownId), "it has ended");
    }
    // The request goes first, even if there is credit for the data.
    pair.give_credit(Client, 1);
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), []);
    assert_eq!(pair.end(Server).session.leftovers(), []);
    pair.give_bidi_credit(Client, 1);
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Server), [control(Peer(0), publish("a"))]);
    pair.control(Server, Peer(0), publish_ok()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Server, Peer(0));
    assert_eq!(received, Received::new(&["group 0: 0/1 x end"], &[]));
    pair.give_credit(Client, 1);
    pair.run(&mut Choices::default());
    let streams = ["group 0: 0/1 x end", "group 1: 0/1 x end"];
    let expected = Received::new(&streams, &[]).done(Done::TRACK_ENDED);
    assert_eq!(pair.received(Server, Peer(0)), expected);
    // For the application, the request was over, so the answer is no news.
    let events = pair.take_events(Client);
    let is_answer = |event: &Event| matches!(event, Event::Control { .. });
    assert!(!events.iter().any(is_answer), "{events:?}");
    pair.assert_clean();
}

/// The whole life of a track, before anything can be sent.
#[rstest]
fn a_track_that_ends_before_its_request_is_sent(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        bidi_credit: [0, 0],
        ..Options::default()
    };
    let mut pair = Pair::connected(version, options);
    pair.control(Client, Local(0), publish("a")).unwrap();
    pair.write(Client, Local(0), track_ended()).unwrap();
    pair.give_bidi_credit(Client, 1);
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(0), publish_ok()).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::default().done(Done::TRACK_ENDED);
    assert_eq!(pair.received(Server, Peer(0)), expected);
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// The end of a PUBLISH

#[rstest]
fn cancelling_a_publish(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] accept: bool,
    #[values(Client, Server)] by: Role,
) {
    let mut pair = published(version, PublishParameters::default());
    let now = pair.now;
    if accept {
        pair.control(Server, Peer(0), publish_ok()).unwrap();
    }
    pair.write(Client, Local(0), begin(A, 0)).unwrap();
    pair.write(Client, Local(0), object(A, 0, 0, 5, now))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.take_events(Client);
    pair.take_events(Server);
    let request_id = if by == Client { Local(0) } else { Peer(0) };
    pair.cancel(by, request_id).unwrap();
    pair.run(&mut Choices::default());
    if by == Server {
        let events = pair.take_events(Client);
        let cancelled = Event::DeliveryCancelled {
            request_id: Local(0),
            data_stream_id: A,
            code: CANCELLED,
        };
        assert_eq!(events[0], cancelled);
        if accept {
            let cancel = Event::Cancel {
                request_id: Local(0),
                code: Some(CANCELLED),
            };
            assert_eq!(events[1..], [cancel]);
        } else {
            rejected_with(&events[1..], Local(0));
        }
    } else if accept {
        // The payload of draft 18 has not begun, so it has no object to show.
        let received = pair.received(Server, Peer(0));
        let stream = match version {
            Draft18 => "group 0: reset 1",
            Draft22 => "group 0: 0/5 reset 1",
        };
        let expected = Received::new(&[stream], &[]).done(Done::INTERNAL_ERROR);
        assert_eq!(received, expected);
    } else {
        let cancel = Event::Cancel {
            request_id: Peer(0),
            code: Some(CANCELLED),
        };
        assert_eq!(pair.take_events(Server), [cancel]);
        assert_eq!(pair.received(Server, Peer(0)), Received::default());
    }
    pair.assert_clean();
}

/// 9.9: streams that PUBLISH_DONE has counted may still come.
#[rstest]
fn waiting_for_missing_streams(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = accepted(version, MoQSettings::default());
    solo.uni(StreamId::Peer(10), &subgroup(), true);
    receive_done(&mut solo, Some(3));
    solo.wait(GRACE - Duration::from_millis(1));
    solo.uni(StreamId::Peer(11), &subgroup(), false);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!((received.streams.len(), received.done), (2, None));
    // The next one gets as much time, and then the wait is over.
    solo.wait(GRACE - Duration::from_millis(1));
    assert!(solo.end.session.poll_timeout().is_some());
    solo.wait(Duration::from_millis(1));
    assert_eq!(solo.end.session.poll_timeout(), None);
    // Nothing new is taken, but this one is open. It may go on.
    solo.uni(StreamId::Peer(12), &subgroup(), false);
    solo.wait(10 * ONE_SECOND);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!((received.streams.len(), received.done), (2, None));
    solo.data(StreamId::Peer(11), &[], true);
    let received = Received::of(&solo.end.data, Peer(0));
    let stream = "group 0: 0/1 a end";
    let expected = Received::new(&[stream, stream], &[]);
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// PUBLISH_DONE overtakes data, so on a slow line the streams that it counted may take much
/// longer than the timeout.
#[rstest]
fn waiting_while_other_data_comes(#[values(Draft18, Draft22)] version: Version) {
    // Data of any stream, also if nobody knows whose it is.
    let other = |solo: &mut Solo| {
        solo.data(StreamId::Peer(10), &hex("00 01 'b"), false);
    };
    let step = GRACE - Duration::from_millis(1);
    let mut solo = accepted(version, MoQSettings::default());
    solo.uni(StreamId::Peer(10), &subgroup(), false);
    receive_done(&mut solo, Some(2));
    for _ in 0..5 {
        solo.wait(step);
        other(&mut solo);
    }
    solo.wait(step);
    solo.uni(StreamId::Peer(11), &subgroup(), true);
    solo.data(StreamId::Peer(10), &[], true);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(
        (received.streams.len(), received.done),
        (2, Some(Done::TRACK_ENDED))
    );
    solo.assert_open();

    // But not for ever, and the peer may have counted wrong.
    let mut solo = accepted(version, MoQSettings::default());
    solo.uni(StreamId::Peer(10), &subgroup(), false);
    receive_done(&mut solo, Some(2));
    let since = solo.now;
    while solo.end.session.poll_timeout().is_some() {
        assert!(solo.now - since < MoQSettings::default().max_publish_done_timeout);
        solo.wait(ONE_SECOND);
        other(&mut solo);
    }
    assert_eq!(
        solo.now - since,
        MoQSettings::default().max_publish_done_timeout
    );
    solo.data(StreamId::Peer(10), &[], true);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received.done, Some(Done::TRACK_ENDED));

    // If the publisher does not know the count, nothing says that something is missing.
    let mut solo = accepted(version, MoQSettings::default());
    solo.uni(StreamId::Peer(10), &subgroup(), false);
    receive_done(&mut solo, None);
    solo.wait(ONE_SECOND);
    other(&mut solo);
    solo.wait(GRACE - ONE_SECOND);
    assert_eq!(solo.end.session.poll_timeout(), None);
}

/// The count is all there is to wait for.
#[rstest]
fn publish_done_with_all_streams(#[values(Draft18, Draft22)] version: Version) {
    for count in [Some(0), Some(1), None] {
        let mut solo = accepted(version, MoQSettings::default());
        solo.uni(StreamId::Peer(10), &subgroup(), true);
        receive_done(&mut solo, count);
        let received = Received::of(&solo.end.data, Peer(0));
        assert_eq!(received.done.is_some(), count.is_some(), "{count:?}");
        if count.is_none() {
            solo.wait(GRACE);
        }
        let received = Received::of(&solo.end.data, Peer(0));
        assert_eq!(received.done, Some(Done::TRACK_ENDED), "{count:?}");
        // Our half ends too.
        assert!(solo.written(StreamId::Peer(1)).1);
        // What comes now is of no interest.
        solo.take_actions();
        solo.uni(StreamId::Peer(11), &subgroup(), false);
        let stop = TransportAction::StopSending {
            stream_id: StreamId::Peer(11),
            code: CANCELLED,
        };
        assert_eq!(solo.take_actions(), [stop]);
        assert_eq!(solo.end.session.leftovers(), []);
        assert_eq!(solo.end.session.poll_timeout(), None);
    }
}

/// Late objects may take as long as their delivery timeout, within reason.
#[rstest]
fn the_wait_follows_the_delivery_timeout(#[values(Draft18, Draft22)] version: Version) {
    let settings = MoQSettings::default().with_max_publish_done_timeout(8 * ONE_SECOND);
    for (timeout, wait) in [
        (ONE_SECOND, GRACE),
        (5 * ONE_SECOND, 5 * ONE_SECOND),
        (60 * ONE_SECOND, 8 * ONE_SECOND),
    ] {
        let quic = TransportType::Quic;
        let mut solo = Solo::with(version, Server, quic, Setup::default(), settings).unwrap();
        solo.uni(
            CONTROL,
            &encoded(version, Frame::Setup(Setup::default())),
            false,
        );
        let millis = timeout.as_millis() as u64;
        let mut publish = PublishRequest::new(track("b"));
        let timeout = (
            property::SUBGROUP_DELIVERY_TIMEOUT,
            PropertyValue::Integer(millis),
        );
        publish.extensions = encode_properties([timeout]).unwrap();
        let frame = Frame::Publish {
            request_id: 0,
            track_alias: 7,
            publish,
        };
        solo.bidi(StreamId::Peer(1), &encoded(version, frame), false);
        solo.control(Peer(0), publish_ok()).unwrap();
        receive_done(&mut solo, Some(1));
        solo.wait(wait - Duration::from_millis(1));
        assert_eq!(solo.end.data, []);
        solo.wait(Duration::from_millis(1));
        assert_eq!(solo.end.data.len(), 1);
    }
}

/// Draft 22 has no such code (3.3.1).
#[rstest]
fn the_end_of_the_filter(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = published(version, PublishParameters::default());
    let done = PublishDone::new(Done::SUBSCRIPTION_ENDED, "");
    let result = pair.write(Client, Local(0), TrackItem::PublishDone(done));
    match version {
        Draft18 => assert_eq!(result, Ok(())),
        Draft22 => assert!(matches!(result, Err(Error::NotSupported(_)))),
    }
}

// ---------------------------------------------------------------------------
// Settings

/// 9.8: at draft 18 they are in the answer, at 22 in a REQUEST_UPDATE.
#[rstest]
fn the_subscriber_changes_what_was_proposed(#[values(Draft18, Draft22)] version: Version) {
    let params = PublishParameters::default().with_forward(false);
    let mut pair = published(version, params);
    let result = pair.write(Client, Local(0), begin(A, 0));
    assert!(is_api_error(&result.unwrap_err()), "paused");

    let filter = LocationFilter::AbsoluteStart(AbsoluteLocation::new(3, 0));
    let ok = PublishOk::default().with_params(
        PublishOkParameters::default()
            .with_filter(filter)
            .with_forward(true)
            .with_priority(9),
    );
    pair.control(Server, Peer(0), Message::PublishOk(ok.clone()))
        .unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    match version {
        Draft18 => assert_eq!(events, [control(Local(0), Message::PublishOk(ok))]),
        Draft22 => {
            let mut update = RequestUpdate::new(Local(0), RequestUpdateParameters::default());
            update.params.filter = Some(filter);
            update.params.forward = Some(true);
            update.params.priority = Some(9);
            let expected = [
                control(Local(0), publish_ok()),
                control(Peer(0), Message::RequestUpdate(update)),
            ];
            assert_eq!(events, expected);
            let result = pair.write(Client, Local(0), begin(A, 3));
            assert!(is_api_error(&result.unwrap_err()), "not updated yet");
            let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
            pair.control(Client, Peer(0), ok).unwrap();
            pair.run(&mut Choices::default());
        }
    }
    // Nobody asked for the update by name, so nobody hears of its answer.
    pair.take_events(Server).retain(|event| {
        assert!(matches!(
            event,
            Event::Control {
                message: Message::Publish(_),
                ..
            }
        ));
        false
    });
    let now = pair.now;
    pair.write(Client, Local(0), begin(A, 2)).unwrap();
    let result = pair.write(Client, Local(0), object(A, 2, 0, 0, now));
    assert!(is_api_error(&result.unwrap_err()), "in front of the filter");
    pair.write(Client, Local(0), begin(B, 3)).unwrap();
    pair.write(Client, Local(0), object(B, 3, 0, 0, now))
        .unwrap();
    pair.write(Client, Local(0), end_of_subgroup(A)).unwrap();
    pair.write(Client, Local(0), end_of_subgroup(B)).unwrap();
    pair.write(Client, Local(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Server, Peer(0));
    assert!(received.streams.contains(&"group 3: 0/0 end".into()));
    assert_eq!(received.done, Some(Done::TRACK_ENDED));
    pair.assert_clean();
}

/// Nothing to change, so nothing is sent. Draft 18 would read a missing FORWARD
/// as "on", so there it is always in the answer.
#[rstest]
fn the_subscriber_agrees_to_what_was_proposed(#[values(Draft18, Draft22)] version: Version) {
    let params = PublishParameters::default().with_forward(false);
    let mut pair = published(version, params);
    pair.control(Server, Peer(0), publish_ok()).unwrap();
    pair.run(&mut Choices::default());
    let mut ok = PublishOk::default();
    ok.params.forward = (version == Draft18).then_some(false);
    let events = pair.take_events(Client);
    assert_eq!(events, [control(Local(0), Message::PublishOk(ok))]);
    let result = pair.write(Client, Local(0), begin(A, 0));
    assert!(is_api_error(&result.unwrap_err()), "still paused");
}

#[rstest]
fn the_group_order_of_a_publish(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = published(version, PublishParameters::default());
    let ok = PublishOk::default()
        .with_params(PublishOkParameters::default().with_group_order(GroupOrder::NewestFirst));
    let result = pair.control(Server, Peer(0), Message::PublishOk(ok));
    match version {
        Draft18 => assert_eq!(result, Ok(())),
        // It could not be changed later, so it cannot be changed here.
        Draft22 => {
            assert!(matches!(result, Err(Error::NotSupported(_))));
            pair.control(Server, Peer(0), publish_ok()).unwrap();
        }
    }
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Client).close, None);
}

// ---------------------------------------------------------------------------
// PUBLISH and SUBSCRIBE for the same track

/// 18, 5.1: our SUBSCRIBE has to end before we accept the PUBLISH.
#[rstest]
fn publish_and_subscribe_cross(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(Client, Local(0), publish("a")).unwrap();
        pair.control(Server, Local(0), subscribe_to("a")).unwrap();
        let mut accepted = false;
        let mut ended = false;
        while pair.step(choices) {
            for event in pair.take_events(Server) {
                match event {
                    Event::Control {
                        request_id: Peer(0),
                        message: Message::Publish(_),
                    } => {
                        pair.control(Server, Peer(0), publish_ok()).unwrap();
                        accepted = true;
                    }
                    Event::Control {
                        request_id: Local(0),
                        message: Message::RequestError(error),
                    } => {
                        let code = RequestErrorCode::DUPLICATE_SUBSCRIPTION;
                        assert_eq!(error.error_code, code);
                        ended = true;
                    }
                    event => panic!("{event:?}"),
                }
            }
        }
        assert!(accepted);
        assert_eq!(ended, version == Draft18);
        let end = pair.end(Client);
        assert_eq!((&end.close, end.closed()), (&None, None));
    });
}

#[rstest]
fn a_publish_of_a_track_that_we_have(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = accepted(version, MoQSettings::default());
    solo.bidi(StreamId::Peer(2), &raw_publish(version, 2, 8), false);
    match version {
        Draft18 => {
            let code = solo.refused_with(StreamId::Peer(2), FrameType::Publish);
            assert_eq!(code, RequestErrorCode::DUPLICATE_SUBSCRIPTION);
            assert_eq!(solo.end.events, []);
        }
        Draft22 => assert_eq!(solo.end.events.len(), 1),
    }
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// What the peer does wrong

#[rstest]
fn wrong_messages_on_a_publish(#[values(Draft18, Draft22)] version: Version) {
    // The session is the publisher.
    let ok = || {
        encoded_on(
            version,
            FrameType::Publish,
            false,
            Frame::PublishOk(PublishOk::default()),
        )
    };
    let done = || {
        encoded_on(
            version,
            FrameType::Publish,
            false,
            publish_done_frame(Some(0)),
        )
    };
    for (name, messages) in [
        ("PUBLISH_DONE from the subscriber", vec![ok(), done()]),
        ("two answers", vec![ok(), ok()]),
    ] {
        let mut solo = Solo::connected(version, Client);
        solo.give_credit();
        solo.control(Local(0), publish("a")).unwrap();
        let stream_id = created(&solo.actions);
        for message in messages {
            solo.assert_open();
            solo.data(stream_id, &message, false);
        }
        assert!(solo.end.close.is_some(), "{name}");
        assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION, "{name}");
    }

    // What comes behind PUBLISH waits for the answer, then it is looked at.
    let mut solo = Solo::connected(version, Server);
    let mut data = raw_publish(version, 0, 7).to_vec();
    data.extend_from_slice(&done());
    data.extend_from_slice(&done());
    solo.bidi(StreamId::Peer(1), &data, true);
    solo.assert_open();
    solo.control(Peer(0), publish_ok()).unwrap();
    assert_eq!(solo.end.data.len(), 1);
    solo.assert_open();

    // A publisher that leaves without PUBLISH_DONE.
    let mut solo = accepted(version, MoQSettings::default());
    solo.data(StreamId::Peer(1), &[], true);
    let expected = Received::default().done(Done::INTERNAL_ERROR);
    assert_eq!(Received::of(&solo.end.data, Peer(0)), expected);
    solo.assert_open();
}

/// 3.7.
#[rstest]
fn a_publish_with_properties_that_we_do_not_know(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    // Data that belongs to it is here already, or comes later.
    solo.uni(StreamId::Peer(5), &subgroup(), false);
    let datagram = vec![0, 7, 0, 0, 0x80, b'x'];
    solo.input(TransportInput::Datagram(datagram.into()));
    assert!(solo.end.session.held_datagram_bytes() > 0);
    let mut publish = PublishRequest::new(track("a"));
    let unknown = (0x7FFE, PropertyValue::Integer(1));
    publish.extensions = encode_properties([unknown]).unwrap();
    let frame = Frame::Publish {
        request_id: 0,
        track_alias: 7,
        publish,
    };
    solo.end.events.clear();
    solo.bidi(StreamId::Peer(1), &encoded(version, frame), false);
    let code = solo.refused_with(StreamId::Peer(1), FrameType::Publish);
    assert_eq!(code, RequestErrorCode::UNSUPPORTED_EXTENSION);
    solo.uni(StreamId::Peer(6), &subgroup(), false);
    for id in [5, 6] {
        let stop = TransportAction::StopSending {
            stream_id: StreamId::Peer(id),
            code: CANCELLED,
        };
        assert!(solo.actions.contains(&stop), "{id}");
    }
    assert_eq!(solo.end.events, []);
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
    assert_eq!(solo.end.session.held_datagram_bytes(), 0);
}

/// Our half of the request, on a session that publishes `track("a")`.
fn publishing(version: Version, params: PublishParameters) -> (Solo, StreamId) {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.take_actions();
    let request = PublishRequest::new(track("a")).with_params(params);
    solo.control(Local(0), Message::Publish(request)).unwrap();
    solo.end.events.clear();
    let stream_id = created(&solo.take_actions());
    (solo, stream_id)
}

/// A subscriber that leaves without an answer.
#[rstest]
fn a_publish_without_an_answer(#[values(Draft18, Draft22)] version: Version) {
    let (mut solo, stream_id) = publishing(version, PublishParameters::default());
    solo.data(stream_id, &[], true);
    let code = rejected_with(&solo.end.events, Local(0));
    assert_eq!(code, RequestErrorCode::INTERNAL_ERROR);
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// The last stream may end in this way too.
#[rstest]
fn publish_done_behind_a_stopped_stream(#[values(Draft18, Draft22)] version: Version) {
    let (mut solo, request) = publishing(version, PublishParameters::default());
    solo.write(Local(0), begin(A, 0)).unwrap();
    let stream_id = match solo.take_actions()[0] {
        TransportAction::CreateUniStream { stream_id, .. } => stream_id,
        ref action => panic!("{action:?}"),
    };
    solo.write(Local(0), track_ended()).unwrap();
    assert_eq!(solo.actions, []);
    solo.input(TransportInput::StopSending {
        stream_id,
        code: CANCELLED,
    });
    assert!(solo.written(request).1, "PUBLISH_DONE and FIN");
    assert_eq!(solo.end.session.leftovers(), []);
}

/// 10.2.12 of draft 18: without FORWARD, the answer means "on".
#[rstest]
fn an_answer_without_parameters(#[values(Draft18, Draft22)] version: Version) {
    let params = PublishParameters::default().with_forward(false);
    let (mut solo, stream_id) = publishing(version, params);
    let frame = Frame::PublishOk(PublishOk::default());
    let data = encoded_on(version, FrameType::Publish, false, frame);
    solo.data(stream_id, &data, false);
    let mut ok = PublishOk::default();
    ok.params.forward = (version == Draft18).then_some(true);
    assert_eq!(solo.end.events, [control(Local(0), Message::PublishOk(ok))]);
    let is_paused = solo.write(Local(0), begin(A, 0)).is_err();
    assert_eq!(is_paused, version == Draft22);
}

/// The peer may be done with the request, but not with the data.
#[rstest]
fn a_reset_behind_publish_done(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = accepted(version, MoQSettings::default());
    let data = encoded_on(
        version,
        FrameType::Publish,
        false,
        publish_done_frame(Some(1)),
    );
    solo.data(StreamId::Peer(1), &data, false);
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(1),
        code: CANCELLED,
    });
    assert_eq!(solo.end.data, []);
    solo.uni(StreamId::Peer(5), &subgroup(), true);
    let expected = Received::new(&["group 0: 0/1 a end"], &[]);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
}

/// 18, 5.1: not when the peer says so, but before we accept.
#[rstest]
fn our_subscribe_gives_way(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.give_credit();
    solo.control(Local(0), subscribe_to("b")).unwrap();
    let ours = created(&solo.actions);
    solo.bidi(StreamId::Peer(1), &raw_publish(version, 0, 7), false);
    solo.end.events.clear();
    solo.take_actions();
    solo.control(Peer(0), publish_ok()).unwrap();
    if version == Draft18 {
        let code = rejected_with(&solo.end.events, Local(0));
        assert_eq!(code, RequestErrorCode::DUPLICATE_SUBSCRIPTION);
        let reset = TransportAction::ResetStream {
            stream_id: ours,
            code: CANCELLED,
        };
        assert_eq!(solo.actions[0], reset);
    } else {
        assert_eq!(solo.end.events, []);
    }
}

/// The publisher does not listen any more, but its data may still count.
#[rstest]
fn an_answer_that_nobody_reads(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    let stream_id = StreamId::Peer(1);
    solo.bidi(stream_id, &raw_publish(version, 0, 7), false);
    let code = CANCELLED;
    solo.input(TransportInput::StopSending { stream_id, code });
    solo.uni(StreamId::Peer(5), &subgroup(), true);
    solo.take_actions();
    let ok = PublishOk::default().with_params(PublishOkParameters::default().with_priority(3));
    solo.control(Peer(0), Message::PublishOk(ok)).unwrap();
    assert_eq!(solo.actions, []);
    receive_done(&mut solo, Some(1));
    let expected = Received::new(&["group 0: 0/1 a end"], &[]);
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
    solo.assert_open();
}
