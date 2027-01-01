//! How much may wait for the application on one request, although it has paused nothing.

use rstest::rstest;

use super::moq_session_test_common::*;
use crate::framer::{Frame, FrameType};
use crate::*;

use FlowControlState::{Blocked, Unblocked};
use RequestId::Local;
use Role::Client;
use Version::{Draft18, Draft22};

const LIMIT: usize = 10_000;
/// Of each object.
const SIZE: usize = 900;

/// A client with two tracks, whose application reads only what the test tells it to. The aliases
/// are 7 and 8.
fn two_tracks(version: Version, change: impl FnOnce(&mut MoQSettings)) -> Solo {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_request_receive = LIMIT;
    change(&mut settings);
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    solo.uni(CONTROL, &setup(version, Setup::default()), false);
    solo.give_credit();
    for (id, name) in [(0, "a"), (1, "b")] {
        let stream_id = subscribe_solo(&mut solo, id, name, None);
        accept(&mut solo, stream_id, 7 + id);
    }
    solo.end.reads = false;
    solo.take_actions();
    solo
}

/// The stream of a group begins.
fn begin_group(solo: &mut Solo, id: u64, alias: u8, group: u8) {
    solo.uni(StreamId::Peer(id), &[0x14, alias, group, 0, 0x80], false);
}

/// The next object of a stream, on which every ID follows the one before.
fn next_object(solo: &mut Solo, id: u64) {
    let mut data = vec![0];
    data.extend(varint(SIZE as u64));
    data.extend([b'x'; SIZE]);
    solo.data(StreamId::Peer(id), &data, false);
}

/// Whether the transport reads these streams, after what has happened since the last time.
fn readable(solo: &mut Solo) -> Vec<(u64, bool)> {
    let actions = solo.take_actions().into_iter();
    let changes = actions.filter_map(|action| match action {
        TransportAction::SetReadable {
            stream_id: StreamId::Peer(id),
            enabled,
        } => Some((id, enabled)),
        _ => None,
    });
    changes.collect()
}

/// The application takes one item.
fn take(solo: &mut Solo, id: u64) -> bool {
    let item = solo.end.session.poll_request_data(Local(id));
    solo.actions.extend(solo.end.poll(solo.now));
    solo.end.session.check_counters();
    item.is_some()
}

fn waiting(solo: &Solo) -> usize {
    solo.end.session.buffered_bytes().1
}

/// All streams of a request stop when it has enough, and go on when half of that is read. The
/// other request does not notice.
#[rstest]
fn a_request_that_is_full(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = two_tracks(version, |_| ());
    for id in 50..53 {
        begin_group(&mut solo, id, 7, id as u8);
    }
    let mut count = 0;
    while waiting(&solo) < LIMIT {
        assert_eq!(readable(&mut solo), []);
        next_object(&mut solo, 50);
        count += 1;
    }
    assert!((9..=11).contains(&count), "{count}");
    assert_eq!(readable(&mut solo), [(50, false)]);
    // The others stop with the next piece, and a new one as well.
    next_object(&mut solo, 51);
    assert_eq!(readable(&mut solo), [(51, false)]);
    begin_group(&mut solo, 53, 7, 53);
    assert_eq!(readable(&mut solo), [(53, false)]);
    assert!(waiting(&solo) < LIMIT + 2 * (SIZE + 200));

    begin_group(&mut solo, 60, 8, 0);
    next_object(&mut solo, 60);
    assert_eq!(readable(&mut solo), []);
    while take(&mut solo, 1) {}

    while waiting(&solo) > LIMIT / 2 {
        assert_eq!(readable(&mut solo), []);
        assert!(take(&mut solo, 0));
    }
    let mut streams = readable(&mut solo);
    streams.sort();
    assert_eq!(streams, [(50, true), (51, true), (53, true)]);
    while take(&mut solo, 0) {}
    assert_eq!(readable(&mut solo), []);
    assert_eq!(waiting(&solo), 0);
    solo.assert_open();
}

/// The application can pause it as well, and it goes on when neither of the two holds it back.
#[rstest]
fn a_full_request_that_is_paused_too(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = two_tracks(version, |_| ());
    let flow = |solo: &mut Solo, state| {
        let request_id = Local(0);
        solo.command(Command::FlowControl { request_id, state })
            .unwrap();
        solo.end.session.check_counters();
    };
    begin_group(&mut solo, 50, 7, 0);
    while waiting(&solo) < LIMIT {
        next_object(&mut solo, 50);
    }
    assert_eq!(readable(&mut solo), [(50, false)]);
    flow(&mut solo, Blocked);
    assert!(!take(&mut solo, 0));
    flow(&mut solo, Unblocked);
    assert_eq!(readable(&mut solo), [], "it is still full");
    while waiting(&solo) > LIMIT / 2 {
        assert!(take(&mut solo, 0));
    }
    assert_eq!(readable(&mut solo), [(50, true)]);
    flow(&mut solo, Blocked);
    assert_eq!(readable(&mut solo), [(50, false)]);
    flow(&mut solo, Unblocked);
    assert_eq!(readable(&mut solo), [(50, true)]);
}

/// Nobody can hold them back.
#[rstest]
fn datagrams_above_the_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = two_tracks(version, |_| ());
    let payload = "x".repeat(SIZE);
    for group in 0..50 {
        solo.input(raw_datagram(7, group, 0, &payload));
        assert!(waiting(&solo) < LIMIT + SIZE + 200);
    }
    solo.input(raw_datagram(8, 0, 0, "y"));
    solo.end.reads = true;
    solo.input(raw_datagram(7, 50, 0, "z"));
    let [first, second] = [0, 1].map(|id| Received::of(&solo.end.data, Local(id)).datagrams);
    assert!((9..13).contains(&first.len()), "{}", first.len());
    assert!(!first.contains(&"50/0 z".into()), "there was no room yet");
    assert!(second.into_iter().eq(["0/0 y"]));
    solo.input(raw_datagram(7, 51, 0, "z"));
    let first = Received::of(&solo.end.data, Local(0)).datagrams;
    assert!(first.contains(&"51/0 z".into()));
}

/// The session is full of groups that are complete, and the older ones go. Then there is room for
/// the request again, although the application has taken nothing.
#[rstest]
fn room_without_a_reader(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = two_tracks(version, |settings| {
        settings.buffering_thresholds.per_session_receive = LIMIT + 3_000;
    });
    begin_group(&mut solo, 50, 7, 0);
    while take(&mut solo, 0) {}
    begin_group(&mut solo, 51, 7, 1);
    while waiting(&solo) < LIMIT {
        next_object(&mut solo, 51);
    }
    // Nothing of this one waits, but it is for the same request.
    solo.data(StreamId::Peer(50), &[0], false);
    assert_eq!(readable(&mut solo), [(51, false), (50, false)]);
    solo.data(StreamId::Peer(51), &[], true);
    for id in 60..63 {
        solo.uni(StreamId::Peer(id), &subgroup_of(7, id as u8, 10), true);
    }
    assert_eq!(readable(&mut solo), [(50, true)]);
    assert!(waiting(&solo) <= LIMIT / 2, "{}", waiting(&solo));
    solo.assert_open();
}

/// Two subscriptions to one track of draft 22 share their streams. As long as one of them has
/// room, they go on.
#[test]
fn a_full_request_that_shares_its_streams() {
    let mut solo = two_tracks(Draft22, |_| ());
    solo.control(Local(2), subscribe_to("a")).unwrap();
    let stream = created(&solo.take_actions());
    let frame = Frame::SubscribeOk {
        track_alias: 7,
        subscribe_ok: SubscribeOk::default(),
    };
    let request = FrameType::Subscribe;
    solo.data(stream, &encoded_on(Draft22, request, false, frame), false);
    begin_group(&mut solo, 50, 7, 0);
    for _ in 0..5 {
        next_object(&mut solo, 50);
        while take(&mut solo, 2) {}
    }
    assert_eq!(readable(&mut solo), []);
    while readable(&mut solo).is_empty() {
        next_object(&mut solo, 50);
    }
    // It has stopped because of the stream alone or because both are full.
    assert!(waiting(&solo) >= LIMIT, "{}", waiting(&solo));
    while take(&mut solo, 2) {}
    assert_eq!(readable(&mut solo), [(50, true)]);
}
