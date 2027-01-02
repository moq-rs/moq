//! FETCH, from both sides.

use std::time::{Duration, Instant};

use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::{object as object_without_priority, *};
use crate::code::{RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode};
use crate::filter::LocationFilter;
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{ControlMessage, Fetch, FetchOk, RequestUpdate, RequestUpdateOk};
use crate::object::{DataStreamId, TrackItem};
use crate::parameter::{GroupOrder, RequestUpdateParameters};
use crate::track::AbsoluteLocation;
use crate::transport::{StreamId, TransportAction};
use crate::{Command, Error, Event, RequestId, Role, Version};

use ControlMessage as Message;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn range(start: AbsoluteLocation, end: AbsoluteLocation) -> Option<LocationFilter> {
    Some(LocationFilter::AbsoluteRange { start, end })
}

/// 1.0 to 2.1.
fn fetch() -> Fetch {
    let mut fetch = Fetch::new(track("a"));
    fetch.params.filter = range(at(1, 0), at(2, 1));
    fetch
}

/// Without what is about the streams.
fn requests(mut events: Vec<Event>) -> Vec<Event> {
    events.retain(|event| !matches!(event, Event::FlowControl { .. }));
    events
}

fn fetch_ok(end: AbsoluteLocation) -> Message {
    Message::FetchOk(FetchOk::new(end, false))
}

fn begin_fetch(data_stream_id: DataStreamId) -> TrackItem {
    TrackItem::BeginFetch { data_stream_id }
}

/// Until the answer is out, the track has no default priority.
fn object(stream: DataStreamId, group: u64, id: u64, length: u64, at: Instant) -> TrackItem {
    let mut item = object_without_priority(stream, group, id, length, at);
    if let TrackItem::BeginObject { header, .. } = &mut item {
        header.priority = Some(7);
    }
    item
}

fn end_of_fetch(data_stream_id: DataStreamId) -> TrackItem {
    TrackItem::EndOfFetch { data_stream_id }
}

fn reset(data_stream_id: DataStreamId, code: ResetStreamErrorCode) -> TrackItem {
    TrackItem::Reset {
        data_stream_id,
        code,
    }
}

/// All that `fetch` asks for: three objects, and what lies between them.
fn write_all(pair: &mut Pair, role: Role, request_id: RequestId) {
    let now = pair.now;
    let missing = TrackItem::EndOfNonExistentRange {
        data_stream_id: A,
        end: at(1, u64::MAX),
    };
    let unknown = TrackItem::EndOfUnknownRange {
        data_stream_id: A,
        end: at(2, 0),
    };
    for item in [
        begin_fetch(A),
        object(A, 1, 0, 1, now),
        payload(A, b"x"),
        object(A, 1, 3, 1, now),
        payload(A, b"y"),
        missing,
        unknown,
        object(A, 2, 1, 0, now),
        end_of_fetch(A),
    ] {
        pair.write(role, request_id, item).unwrap();
    }
}

fn all() -> Received {
    let none = format!("none to 1.{}", u64::MAX);
    let text = format!("fetch: 1.0/1 x 1.3/1 y {none} unknown to 2.0 2.1/0 end");
    Received::new(&[&text], &[])
}

/// The client has made the FETCH `Local(0)`, and the server knows it.
fn fetching(version: Version, options: Options) -> Pair {
    let mut pair = Pair::connected(version, options);
    pair.control(Client, Local(0), Message::Fetch(fetch()))
        .unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Server);
    assert_eq!(events, [control(Peer(0), Message::Fetch(fetch()))]);
    pair
}

// ---------------------------------------------------------------------------

/// The answer may go out before the data or behind it, and arrive in any order.
#[rstest]
fn a_fetch_in_every_order(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] subscriber: Role,
    #[values(true, false)] answers_first: bool,
) {
    let publisher = other(subscriber);
    let count = for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.control(subscriber, Local(0), Message::Fetch(fetch()))
            .unwrap();
        pair.run(&mut Choices::default());
        let events = pair.take_events(publisher);
        assert_eq!(events, [control(Peer(0), Message::Fetch(fetch()))]);
        let answer = fetch_ok(at(2, 1));
        if answers_first {
            pair.control(publisher, Peer(0), answer.clone()).unwrap();
        }
        write_all(&mut pair, publisher, Peer(0));
        if !answers_first {
            pair.step(choices);
            pair.control(publisher, Peer(0), answer.clone()).unwrap();
        }
        pair.run(choices);
        assert_eq!(pair.take_events(subscriber), [control(Local(0), answer)]);
        assert_eq!(requests(pair.take_events(publisher)), []);
        assert_eq!(pair.received(subscriber, Local(0)), all());
        pair.assert_clean();
    });
    assert!(count > 3, "{count}");
}

/// In small pieces, and with little room on the way.
#[rstest]
fn a_fetch_in_pieces(#[values(Draft18, Draft22)] version: Version, #[values(1, 3)] split: usize) {
    for_random_orders(50, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.split = split;
        pair.window = 5;
        pair.late_written = true;
        pair.control(Client, Local(0), Message::Fetch(fetch()))
            .unwrap();
        pair.run(choices);
        write_all(&mut pair, Server, Peer(0));
        pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        pair.run(choices);
        assert_eq!(pair.received(Client, Local(0)), all());
        pair.assert_clean();
    });
}

/// 11.4.1: the groups may come from the last to the first, the objects of a group not.
#[rstest]
fn the_newest_group_first(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let now = pair.now;
    let mut fetch = fetch();
    fetch.params.group_order = Some(GroupOrder::NewestFirst);
    pair.control(Client, Local(0), Message::Fetch(fetch))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
    pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
    for (group, id) in [(2, 0), (2, 1), (1, 0), (1, 1)] {
        pair.write(Server, Peer(0), object(A, group, id, 0, now))
            .unwrap();
    }
    for (group, id) in [(1, 1), (1, 0), (2, 0)] {
        let result = pair.write(Server, Peer(0), object(A, group, id, 0, now));
        assert!(is_api_error(&result.unwrap_err()), "{group} {id}");
    }
    pair.write(Server, Peer(0), end_of_fetch(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["fetch: 2.0/0 2.1/0 1.0/0 1.1/0 end"], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);
    pair.assert_clean();
}

/// Only draft 22 can say that it was too late for some objects.
#[rstest]
fn objects_that_timed_out(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = fetching(version, Options::default());
    let late = TrackItem::EndOfTimedOutRange {
        data_stream_id: A,
        end: at(2, 1),
    };
    pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
    pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
    let result = pair.write(Server, Peer(0), late);
    let text = match version {
        Draft18 => {
            assert!(result.is_err());
            "fetch: end"
        }
        Draft22 => {
            assert_eq!(result, Ok(()));
            "fetch: late to 2.1 end"
        }
    };
    pair.write(Server, Peer(0), end_of_fetch(A)).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.received(Client, Local(0)), Received::new(&[text], &[]));
    pair.assert_clean();
}

/// Some of the data may be there before the publisher finds out that it cannot answer.
#[rstest]
fn a_fetch_that_is_refused(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] has_begun: bool,
) {
    for_every_order(|choices| {
        let mut pair = fetching(version, Options::default());
        let code = RequestErrorCode::DOES_NOT_EXIST;
        if has_begun {
            let now = pair.now;
            pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
            pair.write(Server, Peer(0), object(A, 1, 0, 0, now))
                .unwrap();
            pair.step(choices);
            pair.write(Server, Peer(0), reset(A, CANCELLED)).unwrap();
        }
        pair.control(Server, Peer(0), refused(code)).unwrap();
        pair.run(choices);
        // One answer, whatever came first.
        assert_eq!(rejected_with(&pair.take_events(Client), Local(0)), code);
        assert_eq!(requests(pair.take_events(Server)), []);
        pair.assert_clean();
    });
}

/// The subscriber loses interest at any time.
#[rstest]
fn a_fetch_that_is_cancelled(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.split = 1 + choices.next(20);
        pair.control(Client, Local(0), Message::Fetch(fetch()))
            .unwrap();
        for _ in 0..choices.next(4) {
            pair.step(choices);
        }
        if !pair.take_events(Server).is_empty() {
            if choices.next(3) > 0 {
                pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
            }
            write_all(&mut pair, Server, Peer(0));
        }
        for _ in 0..choices.next(12) {
            pair.step(choices);
        }
        // It may be over already.
        let _ = pair.cancel(Client, Local(0));
        assert_eq!(pair.end(Client).open(), []);
        pair.run(choices);
        // Nothing comes behind it, which the harness checks.
        let is_open = !pair.end(Server).open().is_empty();
        if is_open {
            pair.cancel(Server, Peer(0)).unwrap();
        }
        pair.run(choices);
        pair.assert_clean();
    });
}

/// The publisher gives up. The subscriber sees the end of both, once.
#[rstest]
fn a_publisher_that_gives_up(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] has_answered: bool,
    #[values(true, false)] has_begun: bool,
) {
    for_every_order(|choices| {
        let mut pair = fetching(version, Options::default());
        if has_answered {
            pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        }
        if has_begun {
            pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
        }
        pair.cancel(Server, Peer(0)).unwrap();
        pair.run(choices);
        let events = pair.take_events(Client);
        // A reset may overtake the answer. Then it looks like a refusal.
        match &events[..] {
            [
                Event::Control {
                    message: Message::FetchOk(_),
                    ..
                },
            ] => {
                let streams = pair.received(Client, Local(0)).streams;
                assert!(streams[0].contains("reset"), "{streams:?}");
            }
            events => {
                rejected_with(events, Local(0));
            }
        }
        pair.assert_clean();
    });
}

/// The publisher resets only the data. It has nothing else to say, so the FETCH ends.
#[rstest]
fn data_that_is_reset(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] answers_first: bool,
) {
    for_every_order(|choices| {
        let mut pair = fetching(version, Options::default());
        let now = pair.now;
        if answers_first {
            pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        }
        pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
        pair.write(Server, Peer(0), object(A, 1, 0, 0, now))
            .unwrap();
        pair.step(choices);
        let code = ResetStreamErrorCode::INTERNAL_ERROR;
        pair.write(Server, Peer(0), reset(A, code)).unwrap();
        if !answers_first {
            pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        }
        pair.run(choices);
        assert_eq!(pair.end(Client).open(), []);
        assert_eq!(pair.end(Server).open(), []);
        pair.assert_clean();
    });
}

/// 9.12: an end before the start.
#[rstest]
fn an_answer_that_cannot_be(#[values(Draft18, Draft22)] version: Version) {
    let answer = |end| {
        let mut solo = Solo::connected(version, Client);
        solo.give_credit();
        solo.control(Local(0), Message::Fetch(fetch())).unwrap();
        let stream_id = created(&solo.take_actions());
        let ok = Frame::FetchOk(FetchOk::new(end, false));
        let ok = encoded_on(version, FrameType::Fetch, false, ok);
        solo.data(stream_id, &ok, false);
        solo
    };
    assert_eq!(answer(at(0, 5)).closed_with(), Code::PROTOCOL_VIOLATION);
    answer(at(1, 0)).assert_open();
}

/// FETCH_OK and FIN are there, but the stream with the data was reset before its header.
#[rstest]
fn data_that_never_comes(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.control(Local(0), Message::Fetch(fetch())).unwrap();
    let stream_id = created(&solo.take_actions());
    let ok = Frame::FetchOk(FetchOk::new(at(2, 1), false));
    let ok = encoded_on(version, FrameType::Fetch, false, ok);
    solo.data(stream_id, &ok, true);
    assert_eq!(solo.end.data, []);
    assert_eq!(solo.end.open().len(), 1);
    solo.wait(Duration::from_secs(60));
    let received = Received::of(&solo.end.data, Local(0));
    let code = ResetStreamErrorCode::INTERNAL_ERROR;
    let expected = format!("fetch: reset {}", code.0);
    assert_eq!(received.streams, [expected]);
    assert_eq!(solo.end.open(), []);
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// What the application of the publisher may not do.
#[rstest]
fn mistakes_of_the_publisher(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = fetching(version, Options::default());
    let now = pair.now;
    let fails = |pair: &mut Pair, item: TrackItem| {
        let text = format!("{item:?}");
        let error = pair.write(Server, Peer(0), item).expect_err(&text);
        assert!(is_api_error(&error), "{error:?} for {text}");
    };
    fails(&mut pair, begin(A, 1));
    fails(&mut pair, datagram(1, 0, "x", now));
    fails(&mut pair, track_ended());
    let result = pair.control(Server, Peer(0), subscribe_ok());
    assert!(is_api_error(&result.unwrap_err()));
    // The end is inclusive, and lies in what was asked for.
    for end in [at(0, 9), at(2, 2)] {
        let result = pair.control(Server, Peer(0), fetch_ok(end));
        assert!(is_api_error(&result.unwrap_err()), "{end:?}");
    }
    pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
    fails(&mut pair, object_without_priority(A, 1, 0, 0, now));
    pair.control(Server, Peer(0), fetch_ok(at(2, 0))).unwrap();
    pair.write(Server, Peer(0), object_without_priority(A, 1, 0, 0, now))
        .unwrap();
    fails(&mut pair, begin_fetch(B)); // It has one stream.
    fails(&mut pair, object(A, 0, 9, 0, now));
    fails(&mut pair, object(A, 2, 2, 0, now));
    fails(&mut pair, end_of_subgroup(A));
    pair.write(Server, Peer(0), object(A, 1, 1, 1, now))
        .unwrap();
    fails(&mut pair, end_of_fetch(A)); // The payload is missing.
    pair.write(Server, Peer(0), payload(A, b"x")).unwrap();
    fails(&mut pair, object(A, 1, 0, 0, now)); // Not in order.
    pair.write(Server, Peer(0), end_of_fetch(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["fetch: 1.0/0 1.1/1 x end"], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);
    pair.assert_clean();
}

/// What the application of the subscriber may not do.
#[rstest]
fn mistakes_of_the_subscriber(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let mut never = |filter| {
        let mut fetch = fetch();
        fetch.params.filter = Some(filter);
        let result = pair.control(Client, Local(0), Message::Fetch(fetch));
        assert!(is_api_error(&result.unwrap_err()), "{filter:?}");
    };
    // They would all be refused with INVALID_RANGE.
    never(LocationFilter::NextObject);
    never(LocationFilter::RelativeStart(0));
    never(range(at(2, 1), at(1, 0)).unwrap());
    let mut relative = fetch();
    relative.params.filter = Some(LocationFilter::RelativeStart(2));
    let result = pair.control(Client, Local(0), Message::Fetch(relative));
    match version {
        // Only with a subscription, which is what a fill does.
        Draft18 => assert!(matches!(result, Err(Error::NotSupported(_))), "{result:?}"),
        Draft22 => assert_eq!(result, Ok(())),
    }
    let id = Local(1);
    pair.control(Client, id, Message::Fetch(fetch())).unwrap();
    let result = pair.write(Client, id, begin_fetch(A));
    assert!(is_api_error(&result.unwrap_err()));
    let result = pair.control(Client, id, fetch_ok(at(2, 1)));
    assert!(is_api_error(&result.unwrap_err()));
    assert_eq!(pair.end(Client).close, None);
}

/// 9.11.1: a range that can have nothing in it.
#[rstest]
fn a_range_that_is_empty(#[values(Draft18, Draft22)] version: Version) {
    let mut fetch = fetch();
    fetch.params.filter = match version {
        Draft18 => range(at(2, 1), at(1, 0)),
        // It cannot even write such a range, but one that begins behind the last object.
        Draft22 => Some(LocationFilter::RelativeStart(0)),
    };
    let mut solo = Solo::connected(version, Server);
    let frame = Frame::Fetch {
        request_id: 0,
        fetch,
    };
    solo.bidi(StreamId::Peer(1), &encoded(version, frame), true);
    let code = solo.refused_with(StreamId::Peer(1), FrameType::Fetch);
    assert_eq!(code, RequestErrorCode::INVALID_RANGE);
    assert_eq!(solo.end.open(), []);
    solo.assert_open();
}

/// 11.4: a stream that names a FETCH that we know nothing of, or not any more.
#[rstest]
fn a_stream_of_no_fetch(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.control(Local(0), Message::Fetch(fetch())).unwrap();
    let cancel = Command::Cancel {
        request_id: Local(0),
        code: Some(CANCELLED),
    };
    solo.command(cancel).unwrap();
    solo.take_actions();
    // FETCH_HEADER with the Request ID 0.
    let stream_id = StreamId::Peer(1);
    solo.uni(stream_id, &super::hex("05 00"), false);
    let stops = |action: &TransportAction| match action {
        TransportAction::StopSending { stream_id: id, .. } => *id == stream_id,
        _ => false,
    };
    assert!(solo.actions.iter().any(stops), "{:?}", solo.actions);
    assert_eq!(solo.end.data, []);
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// REQUEST_UPDATE

fn update_priority(existing: RequestId, priority: u8) -> Message {
    let params = RequestUpdateParameters::default().with_priority(priority);
    Message::RequestUpdate(RequestUpdate::new(existing, params))
}

#[rstest]
fn an_update_of_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = fetching(version, Options::default());
    let now = pair.now;
    pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
    pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
    pair.write(Server, Peer(0), object(A, 1, 0, 0, now))
        .unwrap();
    pair.run(&mut Choices::default());
    let before = pair.priorities(Server);
    pair.control(Client, Local(1), update_priority(Local(0), 3))
        .unwrap();
    pair.run(&mut Choices::default());
    let event = control(Peer(1), update_priority(Peer(0), 3));
    assert_eq!(requests(pair.take_events(Server)), [event]);
    let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
    pair.control(Server, Peer(1), ok).unwrap();
    assert_ne!(pair.priorities(Server), before);
    // A FETCH has nothing else that could change.
    let params = RequestUpdateParameters::default().with_forward(false);
    let forward = Message::RequestUpdate(RequestUpdate::new(Local(0), params));
    let result = pair.control(Client, Local(2), forward);
    assert!(result.is_err());
    pair.write(Server, Peer(0), end_of_fetch(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["fetch: 1.0/0 end"], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);
    pair.assert_clean();
}

/// 9.5: that ends the FETCH too, with the stream that is open.
#[rstest]
fn a_failed_update_of_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(100, |choices| {
        let mut pair = fetching(version, Options::default());
        let now = pair.now;
        pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
        pair.write(Server, Peer(0), object(A, 1, 0, 0, now))
            .unwrap();
        pair.run(choices);
        pair.control(Client, Local(1), update_priority(Local(0), 3))
            .unwrap();
        pair.run(choices);
        let code = RequestErrorCode::UNAUTHORIZED;
        pair.control(Server, Peer(1), refused(code)).unwrap();
        pair.run(choices);
        assert_eq!(pair.end(Client).open(), []);
        assert_eq!(pair.end(Server).open(), []);
        let streams = pair.received(Client, Local(0)).streams;
        assert!(streams[0].starts_with("fetch: 1.0/0 reset"), "{streams:?}");
        pair.assert_clean();
    });
}

/// The data can be through before the answer to an update.
#[rstest]
fn an_update_that_comes_too_late(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(200, |choices| {
        let mut pair = fetching(version, Options::default());
        pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        write_all(&mut pair, Server, Peer(0));
        for _ in 0..choices.next(4) {
            pair.step(choices);
        }
        let id = Local(1);
        let is_sent = pair.control(Client, id, update_priority(Local(0), 3));
        pair.run(choices);
        assert_eq!(pair.received(Client, Local(0)), all());
        // The update has one answer, if it was sent at all.
        assert_eq!(pair.end(Client).open(), [], "{is_sent:?}");
        pair.assert_clean();
    });
}

// ---------------------------------------------------------------------------

#[rstest]
fn closing_with_a_fetch(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] has_answered: bool,
) {
    for_every_order(|choices| {
        let mut pair = fetching(version, Options::default());
        if has_answered {
            pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
        }
        pair.write(Server, Peer(0), begin_fetch(A)).unwrap();
        pair.run(&mut Choices::default());
        let close = Command::Close {
            code: Code::NO_ERROR,
            reason: String::new(),
        };
        pair.command(Server, close).unwrap();
        pair.run(choices);
        for end in &pair.ends {
            assert!(end.closed().is_some());
            assert_eq!(end.open(), []);
            assert_eq!(end.session.leftovers(), []);
        }
    });
}

/// A session that is ending finishes its FETCHes first.
#[rstest]
fn draining_with_a_fetch(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = fetching(version, Options::default());
    pair.command(Client, Command::Drain).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Client).close, None);
    write_all(&mut pair, Server, Peer(0));
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Client).close, None);
    pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
    pair.run(&mut Choices::default());
    pair.wait(Duration::from_secs(5));
    let close = pair.end(Client).close.as_ref().map(|(code, _)| *code);
    assert_eq!(close, Some(Code::NO_ERROR));
    assert_eq!(pair.received(Client, Local(0)), all());
}

/// Without a stream, the data waits in the session.
#[rstest]
fn a_fetch_without_credit(#[values(Draft18, Draft22)] version: Version) {
    let options = Options {
        uni_credit: [10, 1], // For the control stream.
        ..Options::default()
    };
    let mut pair = fetching(version, options);
    pair.control(Server, Peer(0), fetch_ok(at(2, 1))).unwrap();
    write_all(&mut pair, Server, Peer(0));
    pair.run(&mut Choices::default());
    assert_eq!(pair.received(Client, Local(0)), Received::default());
    pair.give_credit(Server, 1);
    pair.run(&mut Choices::default());
    assert_eq!(pair.received(Client, Local(0)), all());
    pair.assert_clean();
}

/// Bytes behind a request that ends with FIN.
#[rstest]
fn the_stream_of_the_request_ends(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.give_credit();
    let frame = Frame::Fetch {
        request_id: 0,
        fetch: fetch(),
    };
    let stream_id = StreamId::Peer(1);
    solo.bidi(stream_id, &encoded(version, frame), true);
    solo.control(Peer(0), fetch_ok(at(2, 1))).unwrap();
    solo.write(Peer(0), begin_fetch(A)).unwrap();
    solo.write(Peer(0), end_of_fetch(A)).unwrap();
    // Both streams have ended, and the answer is there once.
    assert!(solo.written(stream_id).1);
    let context = StreamContext::Request {
        request: FrameType::Fetch,
        update: false,
    };
    let frames = solo.sent_frames(stream_id, context);
    assert!(matches!(frames[..], [Frame::FetchOk(_)]), "{frames:?}");
    solo.assert_open();
}
