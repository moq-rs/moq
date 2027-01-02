//! Data that is too old is not sent (5.2).

use std::time::Duration;

use bytes::Bytes;
use rstest::rstest;
use sansio::Protocol;

use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, ResetStreamErrorCode};
use crate::message::{
    ControlMessage, RequestUpdate, RequestUpdateOk, SubscribeOk, SubscribeRequest,
};
use crate::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem,
};
use crate::parameter::{RequestUpdateParameters, SubscribeParameters};
use crate::property::{PropertyValue, encode_properties};
use crate::stats::MoQStatsEvent;
use crate::{Command, Error, Event, RequestId, Role, Timed, Version, property};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const TOO_LATE: ResetStreamErrorCode = ResetStreamErrorCode::DELIVERY_TIMEOUT;

fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The timeouts of the subscriber, in milliseconds.
fn timeouts(object: Option<u64>, subgroup: Option<u64>) -> SubscribeParameters {
    SubscribeParameters {
        object_delivery_timeout: object.map(millis),
        subgroup_delivery_timeout: subgroup.map(millis),
        ..SubscribeParameters::default()
    }
}

fn with_credit(uni_credit: u64) -> Options {
    let mut options = Options {
        uni_credit: [1, uni_credit],
        ..Options::default()
    };
    options.settings.events.stats = true;
    options
}

fn cancelled(data_stream_id: DataStreamId) -> Event {
    Event::DeliveryCancelled {
        request_id: Peer(0),
        data_stream_id,
        code: TOO_LATE,
    }
}

fn is_cancelled(pair: &mut Pair, stream: DataStreamId) -> bool {
    pair.take_events(Server).contains(&cancelled(stream))
}

fn write(pair: &mut Pair, items: impl IntoIterator<Item = TrackItem>) {
    for item in items {
        pair.write(Server, Peer(0), item).unwrap();
    }
}

fn finish(pair: &mut Pair) -> Received {
    write(pair, [track_ended()]);
    pair.run(&mut Choices::default());
    pair.wait(Duration::from_secs(5));
    pair.run(&mut Choices::default());
    pair.assert_clean();
    pair.received(Client, Local(0))
}

/// The exit of phase 4: an object that has waited too long outside the core.
#[rstest]
fn an_object_that_comes_too_late(
    #[values(Draft18, Draft22)] version: Version,
    #[values(1, 10)] credit: u64,
) {
    let mut pair = Pair::subscribed_with(version, with_credit(credit), timeouts(Some(100), None));
    let at = pair.now;
    write(
        &mut pair,
        [begin(A, 0), object(A, 0, 0, 1, at), payload(A, b"a")],
    );
    pair.run(&mut Choices::default());
    pair.wait(millis(99));
    assert!(!is_cancelled(&mut pair, A));
    pair.wait(millis(21));
    if credit == 1 {
        // It waited for credit, and never got any.
        assert!(is_cancelled(&mut pair, A));
        assert_eq!(pair.streams_of(Server), 2 - 1);
        let done = finish(&mut pair);
        assert_eq!(done, Received::default().done(Done::TRACK_ENDED));
        return;
    }
    // What was sent in time is not affected.
    assert!(!is_cancelled(&mut pair, A));
    let now = pair.now;
    let fresh = now - millis(99);
    write(&mut pair, [object(A, 0, 1, 1, fresh), payload(A, b"b")]);
    write(&mut pair, [object(A, 0, 2, 1, at)]);
    assert!(is_cancelled(&mut pair, A));
    let result = pair.write(Server, Peer(0), object(A, 0, 3, 1, now));
    assert_eq!(result, Err(Error::UnknownId));
    let received = finish(&mut pair);
    let [stream] = &received.streams[..] else {
        panic!("{received:?}");
    };
    // The reset overtakes the rest, but nothing of the late object is there.
    assert!(!stream.contains("2/1"), "{stream}");
    assert!(
        stream.ends_with(&format!("reset {}", TOO_LATE.0)),
        "{stream}"
    );
}

/// The transport is slow, so the object waits in the core.
#[rstest]
fn an_object_that_waits_too_long(#[values(Draft18, Draft22)] version: Version) {
    let mut options = with_credit(10);
    options.settings.buffering_thresholds.per_stream_send = 200;
    let mut pair = Pair::subscribed_with(version, options, timeouts(Some(100), None));
    pair.window = 0;
    let at = pair.now;
    let mut write_a = vec![begin(A, 0), object(A, 0, 0, 95, at), payload(A, &[0; 95])];
    write_a.push(object(A, 0, 1, 0, at + millis(0)));
    write(&mut pair, write_a);
    assert_eq!(
        pair.end(Server).session.poll_timeout(),
        Some(at + millis(100))
    );
    pair.wait(millis(100));
    assert!(is_cancelled(&mut pair, A));
    // The transport threw away what it had.
    assert_eq!(pair.end(Server).session.buffered_bytes().0, 0);
    assert_eq!(pair.end(Server).session.poll_timeout(), None);
    finish(&mut pair);
}

/// Everything is with the transport, so there is nothing left to stop.
#[rstest]
fn an_object_that_the_transport_has(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(Some(100), None);
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    pair.window = 0;
    let at = pair.now;
    write(
        &mut pair,
        [begin(A, 0), object(A, 0, 0, 1, at), payload(A, b"a")],
    );
    assert_eq!(pair.end(Server).session.poll_timeout(), None);
    pair.wait(Duration::from_secs(9));
    write(&mut pair, [end_of_subgroup(A)]);
    let received = finish(&mut pair);
    let expected = Received::new(&["group 0: 0/1 a end"], &[]);
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
}

/// For a datagram, both timeouts mean the same.
#[rstest]
#[case(timeouts(Some(100), None))]
#[case(timeouts(None, Some(100)))]
#[case(timeouts(Some(300), Some(100)))]
fn datagrams_that_come_too_late(
    #[values(Draft18, Draft22)] version: Version,
    #[case] params: SubscribeParameters,
) {
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    pair.wait(Duration::from_secs(1));
    let now = pair.now;
    for (id, age) in [(0, 0), (1, 99), (2, 100), (3, 500)] {
        write(&mut pair, [datagram(0, id, "d", now - millis(age))]);
    }
    let is_drop = |event: &&Event| {
        matches!(
            event,
            Event::PublisherStats {
                event: MoQStatsEvent::DatagramDropped,
                ..
            }
        )
    };
    let drops = pair.end(Server).optional.iter().filter(is_drop).count();
    assert_eq!(drops, 2);
    pair.run(&mut Choices::default());
    let received = finish(&mut pair);
    assert_eq!(received.datagrams, ["0/0 d", "0/1 d"]);
}

/// The time of a subgroup starts when all of it is known, and stops when the
/// peer has it.
#[rstest]
#[case::notice(true)]
#[case::end_only(false)]
fn a_subgroup_that_takes_too_long(
    #[values(Draft18, Draft22)] version: Version,
    #[case] notice: bool,
    #[values(true, false)] in_time: bool,
) {
    let params = timeouts(None, Some(100));
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    pair.hold_acknowledgements = true;
    let at = pair.now;
    write(
        &mut pair,
        [begin(A, 0), object(A, 0, 0, 1, at), payload(A, b"a")],
    );
    pair.wait(Duration::from_secs(9));
    assert!(!is_cancelled(&mut pair, A), "it may go on for ever");
    let start = pair.now;
    if notice {
        let complete = Command::SubgroupComplete {
            request_id: Peer(0),
            data_stream_id: A,
            at: start,
        };
        pair.command(Server, complete).unwrap();
        pair.wait(millis(60));
    }
    write(&mut pair, [end_of_subgroup(A)]);
    let timeout = pair.end(Server).session.poll_timeout();
    assert_eq!(timeout, Some(start + millis(100)), "the notice came first");
    if in_time {
        pair.hold_acknowledgements = false;
        pair.run(&mut Choices::default());
        assert_eq!(pair.end(Server).session.poll_timeout(), None);
    }
    pair.wait(millis(100));
    // The application has ended the stream itself, so it hears nothing.
    assert!(!is_cancelled(&mut pair, A));
    let resets = pair.end(Server).optional.iter().filter(|event| {
        let reset = MoQStatsEvent::SubgroupReset {
            data_stream_id: A,
            code: TOO_LATE,
        };
        matches!(event, Event::PublisherStats { event, .. } if *event == reset)
    });
    assert_eq!(resets.count(), usize::from(!in_time));
    let received = finish(&mut pair);
    let end = if in_time {
        "group 0: 0/1 a end".to_owned()
    } else {
        received.streams.first().cloned().unwrap_or_default()
    };
    assert!(end.is_empty() || in_time || end.contains("reset"), "{end}");
    assert_eq!(received.streams.first().cloned().unwrap_or_default(), end);
}

/// The application knows that the subgroup is complete, but has not written all
/// of it in time.
#[rstest]
fn the_rest_of_a_complete_subgroup(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(None, Some(100));
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    let at = pair.now;
    write(
        &mut pair,
        [begin(A, 0), object(A, 0, 0, 1, at), payload(A, b"a")],
    );
    let complete = |at| Command::SubgroupComplete {
        request_id: Peer(0),
        data_stream_id: A,
        at,
    };
    pair.command(Server, complete(at)).unwrap();
    // Only the first notice counts.
    pair.wait(millis(50));
    let now = pair.now;
    pair.command(Server, complete(now)).unwrap();
    assert_eq!(
        pair.end(Server).session.poll_timeout(),
        Some(at + millis(100))
    );
    pair.now += millis(50);
    let now = pair.now;
    pair.end(Server).session.handle_timeout(now).unwrap();
    // The event has not been read yet.
    let late = pair
        .end(Server)
        .session
        .handle_event(Timed::new(now, complete(now)));
    assert_eq!(late, Ok(()));
    pair.wait(millis(0));
    assert!(is_cancelled(&mut pair, A));
    assert_eq!(pair.command(Server, complete(now)), Err(Error::UnknownId));
    finish(&mut pair);
}

fn track_with(object: u64, subgroup: u64) -> Bytes {
    let integer = PropertyValue::Integer;
    encode_properties([
        (property::OBJECT_DELIVERY_TIMEOUT, integer(object)),
        (property::SUBGROUP_DELIVERY_TIMEOUT, integer(subgroup)),
    ])
    .unwrap()
}

/// `Peer(0)`, without credit. The publisher and the subscriber have timeouts for
/// objects.
fn with_both(version: Version, publisher: u64, subscriber: Option<u64>) -> Pair {
    let mut pair = Pair::connected(version, with_credit(1));
    let subscribe = SubscribeRequest::new(track("a")).with_params(timeouts(subscriber, None));
    let message = Message::Subscribe(subscribe);
    pair.control(Client, Local(0), message).unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_extensions(track_with(publisher, 0));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    pair.run(&mut Choices::default());
    pair
}

#[rstest]
#[case(200, None, 200)]
#[case(200, Some(300), 200)]
#[case(200, Some(100), 100)]
#[case(0, Some(100), 100)]
#[case(200, Some(0), 200)]
fn the_smaller_timeout_counts(
    #[values(Draft18, Draft22)] version: Version,
    #[case] publisher: u64,
    #[case] subscriber: Option<u64>,
    #[case] expected: u64,
) {
    let mut pair = with_both(version, publisher, subscriber);
    let at = pair.now;
    write(&mut pair, [begin(A, 0), object(A, 0, 0, 0, at)]);
    let timeout = pair.end(Server).session.poll_timeout();
    assert_eq!(timeout, Some(at + millis(expected)));
}

/// The subscriber may change its timeout while objects wait.
#[rstest]
fn an_update_changes_the_timeout(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = with_both(version, 0, Some(1_000));
    let at = pair.now;
    write(&mut pair, [begin(A, 0), object(A, 0, 0, 0, at)]);
    let update = |pair: &mut Pair, id, timeout| {
        let params =
            RequestUpdateParameters::default().with_object_delivery_timeout(millis(timeout));
        let update = RequestUpdate::new(Local(0), params);
        let message = Message::RequestUpdate(update);
        pair.control(Client, Local(id), message).unwrap();
        pair.run(&mut Choices::default());
        let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
        pair.control(Server, Peer(id), ok).unwrap();
        pair.run(&mut Choices::default());
    };
    update(&mut pair, 1, 500);
    assert_eq!(
        pair.end(Server).session.poll_timeout(),
        Some(at + millis(500))
    );
    pair.wait(millis(300));
    assert!(!is_cancelled(&mut pair, A));
    update(&mut pair, 2, 200);
    assert!(is_cancelled(&mut pair, A));
}

/// The same for a stream that has ended for us.
#[rstest]
fn an_update_changes_the_timeout_after_the_end(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(None, Some(1_000));
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    pair.hold_acknowledgements = true;
    let at = pair.now;
    write(&mut pair, [begin(A, 0), end_of_subgroup(A)]);
    assert_eq!(
        pair.end(Server).session.poll_timeout(),
        Some(at + millis(1_000))
    );
    let params = RequestUpdateParameters::default().with_subgroup_delivery_timeout(millis(400));
    let update = RequestUpdate::new(Local(0), params);
    pair.control(Client, Local(1), Message::RequestUpdate(update))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
    pair.control(Server, Peer(1), ok).unwrap();
    assert_eq!(
        pair.end(Server).session.poll_timeout(),
        Some(at + millis(400))
    );
}

/// Draft 22 lets the first object of a subgroup change the timeouts of the track
/// for its subgroup.
#[rstest]
fn the_first_object_changes_the_timeout(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_first: bool,
) {
    let mut pair = with_both(version, 200, None);
    let at = pair.now;
    let mut begin = begin(A, 0);
    if let TrackItem::BeginSubgroup { options, .. } = &mut begin {
        options.begins_with_first_object = is_first;
    }
    let object = |id, timeout| {
        let header = ObjectHeader::new(0, id)
            .with_subgroup(0)
            .with_extensions(track_with(timeout, 0));
        TrackItem::BeginObject {
            data_stream_id: A,
            header,
            length: 0,
            at,
        }
    };
    // The second object cannot change it again.
    write(&mut pair, [begin, object(0, 500), object(1, 100)]);
    let expected = if version == Draft22 && is_first {
        500
    } else {
        200
    };
    let timeout = pair.end(Server).session.poll_timeout();
    assert_eq!(timeout, Some(at + millis(expected)));
}

/// A draining session does not wait for data that is too old.
#[rstest]
fn a_late_subgroup_does_not_hold_a_draining_session(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(None, Some(100));
    let mut pair = Pair::subscribed_with(version, with_credit(10), params);
    pair.hold_acknowledgements = true;
    write(&mut pair, [begin(A, 0), end_of_subgroup(A), track_ended()]);
    pair.command(Server, Command::Drain).unwrap();
    assert_eq!(pair.end(Server).close, None);
    pair.wait(millis(100));
    let is_reset = |event: &Event| {
        let reset = MoQStatsEvent::SubgroupReset {
            data_stream_id: A,
            code: TOO_LATE,
        };
        matches!(event, Event::PublisherStats { event, .. } if *event == reset)
    };
    assert!(pair.end(Server).optional.iter().any(is_reset));
}

/// Credit comes, but the time has passed already, and nobody has said so yet.
#[rstest]
fn credit_that_comes_too_late(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(Some(100), None);
    let mut pair = Pair::subscribed_with(version, with_credit(1), params);
    let at = pair.now;
    write(&mut pair, [begin(A, 0), object(A, 0, 0, 0, at)]);
    pair.now += millis(150);
    let streams = pair.streams_of(Server);
    pair.give_credit(Server, 1);
    assert_eq!(pair.streams_of(Server), streams);
    assert!(is_cancelled(&mut pair, A));
}

/// The timer is that of the oldest object, or of the subgroup if that is over
/// first.
#[rstest]
fn the_first_deadline_counts(#[values(Draft18, Draft22)] version: Version) {
    let params = timeouts(Some(1_000), Some(300));
    let mut pair = Pair::subscribed_with(version, with_credit(1), params);
    let at = pair.now;
    let later = at + millis(100);
    pair.now = later;
    write(
        &mut pair,
        [
            begin(A, 0),
            object(A, 0, 0, 0, at),
            object(A, 0, 1, 0, later),
        ],
    );
    let timeout = |pair: &mut Pair| pair.end(Server).session.poll_timeout();
    assert_eq!(timeout(&mut pair), Some(at + millis(1_000)));
    write(&mut pair, [end_of_subgroup(A)]);
    assert_eq!(timeout(&mut pair), Some(later + millis(300)));
}

/// The timeout of the publisher counts after the end too, and an update that
/// comes too late ends the stream at once.
#[rstest]
fn timeouts_after_the_end(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, with_credit(10));
    pair.control(Client, Local(0), subscribe_to("a")).unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_extensions(track_with(0, 700));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.hold_acknowledgements = true;
    let at = pair.now;
    write(&mut pair, [begin(A, 0), end_of_subgroup(A)]);
    let timeout = |pair: &mut Pair| pair.end(Server).session.poll_timeout();
    assert_eq!(timeout(&mut pair), Some(at + millis(700)));
    pair.wait(millis(300));
    let params = RequestUpdateParameters::default().with_subgroup_delivery_timeout(millis(200));
    let update = RequestUpdate::new(Local(0), params);
    pair.control(Client, Local(1), Message::RequestUpdate(update))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
    pair.control(Server, Peer(1), ok).unwrap();
    assert_eq!(timeout(&mut pair), None);
    let reset = MoQStatsEvent::SubgroupReset {
        data_stream_id: A,
        code: TOO_LATE,
    };
    let mut events = pair.end(Server).optional.iter();
    let is_reset =
        |event: &Event| matches!(event, Event::PublisherStats { event, .. } if *event == reset);
    assert!(events.any(is_reset));
}

/// If the Subgroup ID is that of the first object, that object is the first one
/// of the subgroup.
#[test]
fn a_first_object_that_names_the_subgroup() {
    let mut pair = with_both(Draft22, 200, None);
    let at = pair.now;
    let begin = TrackItem::BeginSubgroup {
        data_stream_id: A,
        group: 0,
        subgroup: SubgroupIdFormat::FirstObject,
        priority: None,
        options: BeginSubgroupOptions::default(),
    };
    let header = ObjectHeader::new(0, 4)
        .with_subgroup(4)
        .with_extensions(track_with(500, 0));
    let object = TrackItem::BeginObject {
        data_stream_id: A,
        header,
        length: 0,
        at,
    };
    write(&mut pair, [begin, object]);
    let timeout = pair.end(Server).session.poll_timeout();
    assert_eq!(timeout, Some(at + millis(500)));
}

/// The publisher can ask to hear when a stream has arrived.
#[rstest]
fn delivered_is_reported_once(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] wanted: bool,
) {
    let mut options = with_credit(10);
    options.settings.events.delivery = wanted;
    let mut pair = Pair::subscribed_with(version, options, timeouts(None, None));
    pair.hold_acknowledgements = true;
    let at = pair.now;
    for (id, group) in [(A, 0), (B, 1)] {
        write(&mut pair, [begin(id, group), object(id, group, 0, 0, at)]);
    }
    pair.wait(millis(30));
    write(&mut pair, [end_of_subgroup(A)]);
    write(
        &mut pair,
        [TrackItem::Reset {
            data_stream_id: B,
            code: ResetStreamErrorCode::CANCELLED,
        }],
    );
    pair.wait(millis(70));
    pair.hold_acknowledgements = false;
    pair.run(&mut Choices::default());
    finish(&mut pair);
    let delivered = pair.end(Server).optional.iter().filter_map(|event| {
        let Event::Delivered {
            request_id,
            data_stream_id,
            latency,
        } = event
        else {
            return None;
        };
        Some((*request_id, *data_stream_id, *latency))
    });
    // The one that was reset has not arrived, and the time counts from the end.
    let expected = [(Peer(0), A, millis(70))];
    let expected = if wanted { &expected[..] } else { &[] };
    assert_eq!(delivered.collect::<Vec<_>>(), expected);
}
