//! Subscriptions that nobody reads, and what they may take from the others.

use std::time::Duration;

use rstest::rstest;

use super::hex;
use super::moq_session_test_common::*;
use crate::code::PublishDoneStatusCode;
use crate::filter::RangeFilter;
use crate::message::{ControlMessage, Fetch, PublishOk, Setup, SubscribeRequest};
use crate::parameter::SubscribeParameters;
use crate::session::receive_streams::MAX_HELD_STREAMS;
use crate::settings::{BufferingThresholds, EventSettings, MoQSettings};
use crate::stats::MoQStatsEvent;
use crate::transport::{
    FlowControlState, StreamId, TransportAction, TransportInput, TransportType,
};
use crate::{Command, Event, RequestId, Role, Version};

use ControlMessage as Message;
use FlowControlState::{Blocked, Unblocked};
use RequestId::{Local, Peer};
use Role::Client;
use Version::{Draft18, Draft22};

const TIMEOUT: Duration = Duration::from_secs(2);
const MS: Duration = Duration::from_millis(1);

/// A client whose peer may not have many streams that wait.
fn solo(version: Version, change: impl FnOnce(&mut MoQSettings)) -> Solo {
    let mut settings = MoQSettings::default()
        .with_events(EventSettings::default().with_stats(true))
        .with_max_unread_streams(4);
    change(&mut settings);
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.give_credit();
    solo
}

/// Two tracks, with the aliases 7 and 8. Returns the streams of the requests.
fn subscribed(solo: &mut Solo) -> [StreamId; 2] {
    let streams = [(0, "a"), (1, "b")].map(|(id, name)| {
        let stream_id = subscribe_solo(solo, id, name, None);
        accept(solo, stream_id, 7 + id);
        stream_id
    });
    solo.take_actions();
    streams
}

fn flow(solo: &mut Solo, id: u64, state: FlowControlState) {
    let request_id = Local(id);
    solo.command(Command::FlowControl { request_id, state })
        .unwrap();
}

fn received(solo: &Solo, id: u64) -> Received {
    Received::of(&solo.end.data, Local(id))
}

/// The streams that we have given up since the last time.
fn stopped(solo: &mut Solo) -> Vec<u64> {
    let actions = solo.take_actions().into_iter();
    let stopped = actions.filter_map(|action| match action {
        TransportAction::StopSending {
            stream_id: StreamId::Peer(id),
            code,
        } => {
            assert_eq!(code, CANCELLED);
            Some(id)
        }
        _ => None,
    });
    stopped.collect()
}

fn resets(solo: &Solo) -> usize {
    let optional = solo.end.optional.iter();
    let is_reset = |event: &&Event| {
        matches!(
            event,
            Event::SubscriberStats {
                event: MoQStatsEvent::SubgroupReset { .. },
                ..
            }
        )
    };
    optional.filter(is_reset).count()
}

/// The streams that stay open are of the paused one, and the other one goes on.
#[rstest]
fn the_oldest_streams_are_given_up(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |_| {});
    subscribed(&mut solo);
    flow(&mut solo, 0, Blocked);
    for group in 0..6 {
        let id = 10 + u64::from(group);
        solo.uni(StreamId::Peer(id), &subgroup_of(7, group, 1), false);
        solo.wait(100 * MS);
        solo.uni(StreamId::Peer(20 + id), &subgroup_of(8, group, 1), false);
    }
    assert_eq!(stopped(&mut solo), []);
    // Two are too many. The second one came 100 ms later.
    solo.wait(TIMEOUT - 601 * MS);
    assert_eq!(stopped(&mut solo), []);
    solo.wait(MS);
    assert_eq!(stopped(&mut solo), [10]);
    solo.wait(100 * MS);
    assert_eq!(stopped(&mut solo), [11]);
    solo.wait(10 * TIMEOUT);
    assert_eq!(stopped(&mut solo), []);
    assert_eq!(resets(&solo), 2);
    // From now on, a new one takes the place of an old one at once.
    solo.uni(StreamId::Peer(16), &subgroup_of(7, 6, 1), false);
    solo.wait(Duration::ZERO);
    assert_eq!(stopped(&mut solo), [12]);

    assert_eq!(received(&solo, 1).streams.len(), 6);
    assert_eq!(received(&solo, 0), Received::default());
    flow(&mut solo, 0, Unblocked);
    let groups = [
        "group 3: 0/1 a",
        "group 4: 0/1 a",
        "group 5: 0/1 a",
        "group 6: 0/1 a",
    ];
    assert_eq!(received(&solo, 0), Received::new(&groups, &[]));
    let mut resumed = solo.take_actions();
    resumed.sort_by_key(|action| format!("{action:?}"));
    assert_eq!(resumed, [13, 14, 15, 16].map(|id| readable(id, true)));
    // What is still under way of the others is not wanted.
    solo.data(StreamId::Peer(10), &[0, 1, b'x'], true);
    solo.assert_open();
    assert_eq!(received(&solo, 0).streams.len(), 4);
}

/// Who reads again in time gets everything.
#[rstest]
fn a_short_pause_costs_nothing(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |_| {});
    subscribed(&mut solo);
    for round in 0..5 {
        flow(&mut solo, 0, Blocked);
        for group in 0..6 {
            let id = 10 * (round + 1) + group;
            let data = subgroup_of(7, u8::try_from(id).unwrap(), 1);
            solo.uni(StreamId::Peer(id), &data, false);
        }
        solo.wait(TIMEOUT - MS);
        flow(&mut solo, 0, Unblocked);
        solo.wait(MS);
        assert_eq!(stopped(&mut solo), []);
    }
    assert_eq!(received(&solo, 0).streams.len(), 30);
}

/// The application has to see how a stream ends that it knows.
#[rstest]
fn a_stream_that_the_application_knows(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |settings| settings.max_unread_streams = 0);
    subscribed(&mut solo);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    flow(&mut solo, 0, Blocked);
    solo.data(StreamId::Peer(5), &[0, 1, b'b'], false);
    solo.wait(TIMEOUT);
    assert_eq!(stopped(&mut solo), [5]);
    flow(&mut solo, 0, Unblocked);
    assert_eq!(received(&solo, 0).streams, ["group 0: 0/1 a reset 1"]);
    assert_eq!(solo.end.session.buffered_bytes(), (0, 0));
}

/// PUBLISH_DONE counts them, and must not wait for them.
#[rstest]
fn publish_done_behind_streams_that_were_given_up(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_early: bool,
) {
    let mut solo = solo(version, |settings| settings.max_unread_streams = 1);
    let [stream_id, _] = subscribed(&mut solo);
    flow(&mut solo, 0, Blocked);
    for group in 0..3 {
        let id = StreamId::Peer(5 + u64::from(group));
        solo.uni(id, &subgroup_of(7, group, 1), false);
    }
    if is_early {
        finish(&mut solo, stream_id, 3);
    }
    solo.wait(TIMEOUT);
    assert_eq!(stopped(&mut solo), [5, 6]);
    if !is_early {
        finish(&mut solo, stream_id, 3);
    }
    flow(&mut solo, 0, Unblocked);
    solo.data(StreamId::Peer(7), &[], true);
    let expected = Received::new(&["group 2: 0/1 a end"], &[]);
    let expected = expected.done(PublishDoneStatusCode::TRACK_ENDED);
    assert_eq!(received(&solo, 0), expected);
}

/// Two subscriptions share the streams, so they go on as long as one of them reads.
#[test]
fn streams_that_somebody_else_reads() {
    let mut solo = solo(Draft22, |settings| settings.max_unread_streams = 1);
    for id in 0..2 {
        let stream_id = subscribe_solo(&mut solo, id, "a", None);
        accept(&mut solo, stream_id, 7);
    }
    solo.take_actions();
    flow(&mut solo, 0, Blocked);
    for group in 0..3 {
        let id = StreamId::Peer(5 + u64::from(group));
        solo.uni(id, &subgroup_of(7, group, 1), false);
    }
    solo.wait(2 * TIMEOUT);
    assert_eq!(stopped(&mut solo), []);
    // From here on, nobody does.
    flow(&mut solo, 1, Blocked);
    solo.wait(TIMEOUT);
    assert_eq!(stopped(&mut solo), [5, 6]);
    flow(&mut solo, 0, Unblocked);
    flow(&mut solo, 1, Unblocked);
    assert_eq!(received(&solo, 0).streams, ["group 2: 0/1 a"]);
    let groups = [
        "group 0: 0/1 a reset 1",
        "group 1: 0/1 a reset 1",
        "group 2: 0/1 a",
    ];
    assert_eq!(received(&solo, 1).streams, groups);
}

/// It is not the publisher who decides how many there are.
#[rstest]
fn a_fetch_waits_for_its_reader(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |settings| settings.max_unread_streams = 0);
    solo.take_actions();
    solo.control(Local(0), Message::Fetch(Fetch::new(track("a"))))
        .unwrap();
    created(&solo.take_actions());
    flow(&mut solo, 0, Blocked);
    solo.uni(StreamId::Peer(5), &[5, 0], false);
    solo.wait(10 * TIMEOUT);
    assert_eq!(stopped(&mut solo), []);
    solo.assert_open();
}

/// Streams that have ended do not count against the peer's limit, but against our memory.
#[rstest]
fn complete_streams_have_a_limit(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] resets: bool,
) {
    let limit = 100_000;
    let mut solo = solo(version, |settings| {
        settings.buffering_thresholds.per_session_receive = limit;
    });
    let [stream_id, _] = subscribed(&mut solo);
    flow(&mut solo, 0, Blocked);
    let count = 2_000;
    for id in 10..10 + count {
        let mut data = vec![0x14, 7];
        data.extend(varint(id));
        data.extend([0, 0x80, 0, 1, b'a']);
        solo.uni(StreamId::Peer(id), &data, !resets);
        if resets {
            let stream_id = StreamId::Peer(id);
            let code = CANCELLED;
            solo.input(TransportInput::ResetStream { stream_id, code });
        }
        let (_, bytes) = solo.end.session.buffered_bytes();
        assert!(bytes <= limit + 1000, "{bytes}");
    }
    assert_eq!(stopped(&mut solo), []);
    // The other one still gets what it wants.
    solo.uni(StreamId::Peer(5000), &subgroup_of(8, 0, 1), false);
    solo.input(raw_datagram(8, 1, 0, "x"));
    let expected = Received::new(&["group 0: 0/1 a"], &["1/0 x"]);
    assert_eq!(received(&solo, 1), expected);
    finish(&mut solo, stream_id, count);
    flow(&mut solo, 0, Unblocked);
    let received = received(&solo, 0);
    assert_eq!(received.done, Some(PublishDoneStatusCode::TRACK_ENDED));
    // The last ones, without a gap.
    let number = u64::try_from(received.streams.len()).unwrap();
    assert!((200..500).contains(&number), "{number}");
    for id in 10 + count - number..10 + count {
        let end = if resets { "reset 1" } else { "end" };
        assert!(
            received
                .streams
                .contains(&format!("group {id}: 0/1 a {end}"))
        );
    }
    assert_eq!(solo.end.session.buffered_bytes(), (0, 0));
}

/// An application that does not answer is one that does not read.
#[rstest]
fn streams_of_a_publish_without_an_answer(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |_| {});
    solo.bidi(StreamId::Peer(2), &raw_publish(version, 1, 7), false);
    for group in 0..6 {
        let id = StreamId::Peer(10 + u64::from(group));
        solo.uni(id, &subgroup_of(7, group, 1), false);
    }
    solo.wait(TIMEOUT - MS);
    assert_eq!(stopped(&mut solo), []);
    solo.wait(MS);
    assert_eq!(stopped(&mut solo), [10, 11]);
    solo.control(Peer(0), Message::PublishOk(PublishOk::default()))
        .unwrap();
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received.streams.len(), 4);
    assert_eq!(received.streams[0], "group 2: 0/1 a");
}

/// If they have ended, their number is limited.
#[rstest]
fn held_streams_that_have_ended(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = solo(version, |_| {});
    solo.bidi(StreamId::Peer(2), &raw_publish(version, 1, 7), false);
    let count = MAX_HELD_STREAMS as u64 + 100;
    for id in 10..10 + count {
        let mut data = vec![0x14, 7];
        data.extend(varint(id));
        data.extend([0, 0x80, 0, 1, b'a']);
        solo.uni(StreamId::Peer(id), &data, true);
    }
    assert_eq!(stopped(&mut solo), []);
    solo.control(Peer(0), Message::PublishOk(PublishOk::default()))
        .unwrap();
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received.streams.len(), MAX_HELD_STREAMS);
    assert!(received.streams.contains(&"group 110: 0/1 a end".into()));
    assert_eq!(solo.end.session.buffered_bytes(), (0, 0));
}

/// Nothing is left of it when the request or the session ends.
#[rstest]
fn the_end_while_streams_wait(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] whole_session: bool,
) {
    let mut solo = solo(version, |_| {});
    let streams = subscribed(&mut solo);
    flow(&mut solo, 0, Blocked);
    for group in 0..6 {
        let id = StreamId::Peer(10 + u64::from(group));
        solo.uni(id, &subgroup_of(7, group, 1), group % 2 == 0);
    }
    if whole_session {
        solo.data(CONTROL, &hex("3F 0000"), false); // There is no such message.
        assert!(solo.end.closed().is_some());
    } else {
        for id in 0..streams.len() as u64 {
            let command = Command::Cancel {
                request_id: Local(id),
                code: Some(CANCELLED),
            };
            solo.command(command).unwrap();
        }
        assert_eq!(stopped(&mut solo).len(), 3);
        solo.wait(10 * TIMEOUT);
    }
    assert_eq!(solo.end.session.leftovers(), []);
}

/// It has more than a stream may have, but all of it is for nobody.
#[test]
fn a_held_stream_that_is_for_nobody() {
    let settings = MoQSettings::default()
        .with_buffering_thresholds(BufferingThresholds::default().with_per_stream_receive(1_000));
    let quic = TransportType::Quic;
    let mut solo = Solo::with(Draft22, Client, quic, Setup::default(), settings).unwrap();
    let theirs = Setup::default().with_max_filter_ranges(1);
    solo.uni(CONTROL, &setup(Draft22, theirs), false);
    solo.give_credit();
    solo.take_actions();
    let subscribe = SubscribeRequest::new(track("a")).with_params(
        SubscribeParameters::default()
            .with_range_filters(vec![RangeFilter::object_id(0, [100..=200]).unwrap()]),
    );
    solo.control(Local(0), Message::Subscribe(subscribe))
        .unwrap();
    let request = created(&solo.take_actions());
    let stream_id = StreamId::Peer(10);
    let readable = |enabled| TransportAction::SetReadable { stream_id, enabled };
    solo.uni(stream_id, &subgroup_of(7, 0, 50), false);
    assert_eq!(solo.take_actions(), [readable(false)]);
    accept(&mut solo, request, 7);
    assert_eq!(solo.take_actions(), [readable(true)]);
    assert_eq!(received(&solo, 0), Received::default());
}
