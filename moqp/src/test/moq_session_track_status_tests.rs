//! TRACK_STATUS, PUBLISH_STATE_NOTIFY, and GOAWAY on the stream of a request.

use std::time::Duration;

use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{RequestErrorCode, SessionCloseErrorCode};
use crate::filter::LocationFilter;
use crate::framer::{Frame, FrameType};
use crate::message::{
    ControlMessage, Fetch, FetchOk, Goaway, PublishStateNotify, RequestUpdate, TrackStatus,
    TrackStatusOk,
};
use crate::object::TrackItem;
use crate::parameter::RequestUpdateParameters;
use crate::track::AbsoluteLocation;
use crate::transport::StreamId;
use crate::{Error, RequestId, Role, Version};

use ControlMessage as Message;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

fn track_status() -> Message {
    Message::TrackStatus(TrackStatus::new(track("a")))
}

fn track_status_ok() -> Message {
    let ok = TrackStatusOk::default().with_largest(AbsoluteLocation::new(4, 2));
    Message::TrackStatusOk(ok)
}

fn goaway(uri: &str, timeout: Option<Duration>) -> Goaway {
    Goaway {
        new_session_uri: uri.to_owned(),
        timeout,
        ..Goaway::default()
    }
}

// ---------------------------------------------------------------------------
// TRACK_STATUS

#[rstest]
fn a_track_status_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
    #[values(true, false)] is_known: bool,
) {
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(who, Local(0), track_status()).unwrap();
        pair.run(choices);
        let events = pair.take_events(other(who));
        assert_eq!(events, [control(Peer(0), track_status())]);
        let answer = if is_known {
            track_status_ok()
        } else {
            refused(RequestErrorCode::DOES_NOT_EXIST)
        };
        pair.control(other(who), Peer(0), answer.clone()).unwrap();
        // One answer.
        let result = pair.control(other(who), Peer(0), answer.clone());
        assert_eq!(result, Err(Error::UnknownId));
        pair.run(choices);
        assert_eq!(pair.take_events(who), [control(Local(0), answer)]);
        assert_eq!(pair.take_events(other(who)), []);
        pair.assert_clean();
    });
}

#[rstest]
fn a_track_status_that_is_cancelled(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(100, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(Client, Local(0), track_status()).unwrap();
        for _ in 0..choices.next(3) {
            pair.step(choices);
        }
        let _ = pair.control(Server, Peer(0), track_status_ok());
        for _ in 0..choices.next(3) {
            pair.step(choices);
        }
        let _ = pair.cancel(Client, Local(0));
        pair.run(choices);
        let _ = pair.cancel(Server, Peer(0));
        pair.run(choices);
        assert_eq!(pair.end(Client).open(), []);
        assert_eq!(pair.end(Server).open(), []);
        pair.assert_clean();
    });
}

/// It has no data, and nothing that could change.
#[rstest]
fn a_track_status_is_no_subscription(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    pair.control(Client, Local(0), track_status()).unwrap();
    pair.run(&mut Choices::default());
    for item in [begin(A, 0), TrackItem::BeginFetch { data_stream_id: A }] {
        assert!(pair.write(Server, Peer(0), item).is_err());
    }
    for answer in [
        subscribe_ok(),
        Message::FetchOk(FetchOk::new(AbsoluteLocation::MIN, false)),
    ] {
        let result = pair.control(Server, Peer(0), answer);
        assert!(is_api_error(&result.unwrap_err()));
    }
    let update = RequestUpdate::new(Local(0), RequestUpdateParameters::default());
    let result = pair.control(Client, Local(1), Message::RequestUpdate(update));
    assert!(is_api_error(&result.unwrap_err()));
    pair.control(Server, Peer(0), track_status_ok()).unwrap();
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// PUBLISH_STATE_NOTIFY (9.10), which only draft 22 has

fn notify(group: u64) -> Message {
    let notify = PublishStateNotify::default().with_largest(AbsoluteLocation::new(group, 0));
    Message::PublishStateNotify(notify)
}

#[test]
fn a_notification() {
    for_every_order(|choices| {
        let mut pair = Pair::subscribed(Draft22, Options::default());
        pair.control(Server, Peer(0), notify(3)).unwrap();
        pair.control(Server, Peer(0), notify(4)).unwrap();
        pair.run(choices);
        let events = pair.take_events(Client);
        assert_eq!(
            events,
            [control(Local(0), notify(3)), control(Local(0), notify(4))]
        );
        pair.write(Server, Peer(0), track_ended()).unwrap();
        pair.run(choices);
        pair.assert_clean();
    });
}

#[rstest]
fn notifications_that_are_wrong(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    pair.run(&mut Choices::default());
    let result = pair.control(Server, Peer(0), notify(3));
    assert!(result.is_err(), "not accepted yet");
    pair.control(Server, Peer(0), subscribe_ok()).unwrap();
    pair.run(&mut Choices::default());
    let result = pair.control(Client, Local(0), notify(3));
    assert!(is_api_error(&result.unwrap_err()));
    let result = pair.control(Server, Peer(0), notify(3));
    assert_eq!(result.is_ok(), version == Draft22, "{result:?}");
    assert_eq!(pair.end(Client).close, None);
}

/// From a subscriber, or at draft 18, it is a violation.
#[rstest]
fn a_notification_that_cannot_be(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    let Message::PublishStateNotify(notify) = notify(3) else {
        unreachable!();
    };
    let frame = Frame::PublishStateNotify(notify);
    // Its format is that of draft 22.
    let data = encoded_on(Draft22, FrameType::Subscribe, false, frame);
    solo.data(StreamId::Peer(1), &data, false);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

// ---------------------------------------------------------------------------
// GOAWAY for one request (9.2)

#[rstest]
fn a_goaway_for_one_subscription(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
) {
    for_every_order(|choices| {
        let mut pair = Pair::subscribed(version, Options::default());
        let (ours, theirs) = match who {
            Client => (Local(0), Peer(0)),
            Server => (Peer(0), Local(0)),
        };
        let uri = if who == Server { "moqt://other/" } else { "" };
        let message = Message::Goaway(goaway(uri, None));
        pair.control(who, ours, message.clone()).unwrap();
        let result = pair.control(who, ours, message.clone());
        assert!(is_api_error(&result.unwrap_err()), "a second one");
        pair.run(choices);
        // A hint. The subscription goes on, and so does the session.
        assert_eq!(pair.take_events(other(who)), [control(theirs, message)]);
        let now = pair.now;
        pair.write(Server, Peer(0), datagram(0, 0, "x", now))
            .unwrap();
        pair.run(choices);
        pair.write(Server, Peer(0), track_ended()).unwrap();
        pair.run(choices);
        assert_eq!(pair.received(Client, Local(0)).datagrams, ["0/0 x"]);
        pair.assert_clean();
    });
}

/// The peer had its time. The other requests stay.
#[rstest]
fn a_goaway_that_nobody_follows(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
) {
    let mut pair = Pair::subscribed(version, Options::default());
    pair.control(Client, Local(1), subscribe_to("b")).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), subscribe_ok()).unwrap();
    pair.run(&mut Choices::default());
    let ours = if who == Client { Local(0) } else { Peer(0) };
    let message = Message::Goaway(goaway("", Some(ONE_SECOND)));
    pair.control(who, ours, message).unwrap();
    pair.run(&mut Choices::default());
    pair.wait(ONE_SECOND / 2);
    assert_eq!(pair.end(who).open().len(), 2);
    pair.wait(ONE_SECOND / 2);
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Client).open(), [(Local(1), Kind::Subscriber)]);
    assert_eq!(pair.end(Server).open(), [(Peer(1), Kind::Publisher)]);
    pair.cancel(Client, Local(1)).unwrap();
    pair.run(&mut Choices::default());
    pair.cancel(Server, Peer(1)).unwrap_or(());
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

/// It ended in time, so nothing happens later.
#[rstest]
fn a_goaway_that_is_followed(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let message = Message::Goaway(goaway("", Some(ONE_SECOND)));
    pair.control(Server, Peer(0), message).unwrap();
    pair.run(&mut Choices::default());
    pair.cancel(Client, Local(0)).unwrap();
    pair.run(&mut Choices::default());
    let _ = pair.cancel(Server, Peer(0));
    pair.wait(2 * ONE_SECOND);
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

/// Also for a FETCH, and for an answer that the peer has not given yet.
#[rstest]
fn a_goaway_for_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let mut fetch = Fetch::new(track("a"));
    let start = AbsoluteLocation::MIN;
    fetch.params.filter = Some(LocationFilter::AbsoluteStart(start));
    pair.control(Client, Local(0), Message::Fetch(fetch))
        .unwrap();
    pair.run(&mut Choices::default());
    let message = Message::Goaway(goaway("", None));
    let result = pair.control(Server, Peer(0), message.clone());
    assert!(is_api_error(&result.unwrap_err()), "needs an answer first");
    let ok = Message::FetchOk(FetchOk::new(AbsoluteLocation::MIN, false));
    pair.control(Server, Peer(0), ok.clone()).unwrap();
    pair.control(Server, Peer(0), message.clone()).unwrap();
    pair.write(Server, Peer(0), TrackItem::BeginFetch { data_stream_id: A })
        .unwrap();
    pair.write(Server, Peer(0), TrackItem::EndOfFetch { data_stream_id: A })
        .unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    assert_eq!(events, [control(Local(0), ok), control(Local(0), message)]);
    assert_eq!(pair.received(Client, Local(0)).streams, ["fetch: end"]);
    pair.assert_clean();
}

/// 9.2: one at most, and a client sends nobody anywhere.
#[rstest]
fn a_goaway_that_cannot_be(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] twice: bool,
) {
    let mut solo = Solo::connected(version, Server);
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    let uri = if twice { "" } else { "moqt://other/" };
    let frame = Frame::Goaway {
        goaway: goaway(uri, None),
        request_id: None,
    };
    let data = encoded_on(version, FrameType::Subscribe, false, frame);
    solo.data(StreamId::Peer(1), &data, false);
    if twice {
        solo.assert_open();
        solo.data(StreamId::Peer(1), &data, false);
    }
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
}

#[rstest]
fn a_client_sends_no_uri(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let message = Message::Goaway(goaway("moqt://other/", None));
    let result = pair.control(Client, Local(0), message);
    assert!(is_api_error(&result.unwrap_err()));
}
