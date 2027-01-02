//! Credit, priorities, and what happens when one side is slower than the other.

use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, SessionCloseErrorCode};
use crate::egress_ack_tracker::MAX_PENDING;
use crate::framer::{Frame, FrameType};
use crate::message::{
    ControlMessage, PublishOk, PublishRequest, RequestUpdate, RequestUpdateOk, Setup, SubscribeOk,
    SubscribeRequest,
};
use crate::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem,
};
use crate::parameter::{
    GroupOrder, PublishOkParameters, RequestUpdateParameters, SubscribeParameters,
};
use crate::property::{PropertyValue, encode_properties};
use crate::session::send_streams::MAX_IN_TRANSPORT;
use crate::settings::{BufferingThresholds, EventSettings, MoQSettings};
use crate::transport::{
    FlowControlState, SendPriority, StreamId, TransportAction, TransportInput, TransportType,
};
use crate::{Command, Error, Event, MoQPublishError, RequestId, Role, Version, property};

use ControlMessage as Message;
use FlowControlState::{Blocked, Unblocked};
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const C: DataStreamId = DataStreamId::new(3);
const D: DataStreamId = DataStreamId::new(4);
const TOO_FAR_BEHIND: Result<(), Error> =
    Err(Error::MoQPublishError(MoQPublishError::TooFarBehind));

fn with_priority(priority: u8) -> SubscribeParameters {
    SubscribeParameters::default().with_priority(priority)
}

fn limits(per_stream: usize, per_session: usize, uni_credit: u64) -> Options {
    let mut settings =
        MoQSettings::default().with_events(EventSettings::default().with_stats(true));
    let thresholds = &mut settings.buffering_thresholds;
    thresholds.per_stream_send = per_stream;
    thresholds.per_session_send = per_session;
    thresholds.per_stream_receive = per_stream;
    thresholds.per_session_receive = per_session;
    Options {
        settings,
        uni_credit: [1, uni_credit],
        ..Options::default()
    }
}

/// `Local(0)` is "a" and `Local(1)` is "b", with these subscriber priorities.
fn two_tracks(version: Version, options: Options, priorities: [u8; 2]) -> Pair {
    let mut pair = Pair::subscribed_with(version, options, with_priority(priorities[0]));
    let subscribe = SubscribeRequest::new(track("b")).with_params(with_priority(priorities[1]));
    let message = Message::Subscribe(subscribe);
    pair.control(Client, Local(1), message).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), subscribe_ok()).unwrap();
    pair.run(&mut Choices::default());
    pair.take_events(Client);
    pair.take_events(Server);
    pair
}

fn update(pair: &mut Pair, id: u64, params: RequestUpdateParameters) {
    let update = RequestUpdate::new(Local(0), params);
    let message = Message::RequestUpdate(update);
    pair.control(Client, Local(id), message).unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
    pair.control(Server, Peer(id), ok).unwrap();
    pair.run(&mut Choices::default());
}

fn new_priority(priority: u8) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_priority(priority)
}

fn flow(pair: &mut Pair) -> Vec<(RequestId, DataStreamId, FlowControlState)> {
    let events = pair.take_events(Server).into_iter();
    let flow = events.filter_map(|event| match event {
        Event::FlowControl {
            request_id,
            data_stream_id,
            state,
        } => Some((request_id, data_stream_id, state)),
        _ => None,
    });
    flow.collect()
}

fn unsent(pair: &mut Pair) -> usize {
    pair.end(Server).session.buffered_bytes().0
}

/// Subscriber priority, request, group and subgroup of each stream, in the order
/// in which they were opened.
fn opened(pair: &Pair) -> Vec<(u8, RequestId, u64)> {
    let data = pair.priorities(Server).into_iter();
    let data = data.filter_map(|priority| match priority {
        SendPriority::Data {
            subscriber,
            request,
            rank,
            ..
        } => Some((subscriber, request, rank.group)),
        _ => None,
    });
    data.collect()
}

// ---------------------------------------------------------------------------
// Credit

#[rstest]
fn credit_goes_to_the_most_important(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1000, 10_000, 1), [9, 5]);
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(1), begin(B, 7)).unwrap();
    pair.write(Server, Peer(1), begin(C, 6)).unwrap();
    assert_eq!(opened(&pair), []);
    pair.give_credit(Server, 1);
    assert_eq!(opened(&pair), [(5, Peer(1), 6)]);
    assert_eq!(flow(&mut pair), [(Peer(1), C, Unblocked)]);
    // While the others wait, the subscriber changes its mind.
    update(&mut pair, 2, new_priority(2));
    pair.write(Server, Peer(0), begin(D, 1)).unwrap();
    pair.give_credit(Server, 2);
    let first = [(5, Peer(1), 6), (2, Peer(0), 0), (2, Peer(0), 1)];
    assert_eq!(opened(&pair), first);
    pair.give_credit(Server, 5);
    assert_eq!(opened(&pair)[3..], [(5, Peer(1), 7)]);
}

/// Neither of them has to wait for all streams of the other one.
#[rstest]
fn equal_tracks_share_the_credit(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1000, 10_000, 1), [5, 5]);
    for id in 0..4 {
        let stream = DataStreamId::new(id);
        pair.write(Server, Peer(0), begin(stream, id)).unwrap();
    }
    for id in 4..8 {
        let stream = DataStreamId::new(id);
        pair.write(Server, Peer(1), begin(stream, id + 100))
            .unwrap();
    }
    for _ in 0..4 {
        pair.give_credit(Server, 1);
    }
    let requests: Vec<_> = opened(&pair).iter().map(|stream| stream.1).collect();
    assert_eq!(requests, [Peer(0), Peer(1), Peer(0), Peer(1)]);
}

/// Streams that are open change their place too, also those that have ended for
/// us but not for the transport.
#[rstest]
fn a_new_priority_for_open_streams(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1000, 10_000, 10), [9, 5]);
    pair.hold_acknowledgements = true;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), begin(B, 1)).unwrap();
    pair.write(Server, Peer(1), begin(C, 2)).unwrap();
    pair.write(Server, Peer(0), end_of_subgroup(B)).unwrap();
    update(&mut pair, 2, new_priority(1));
    let expected = [(1, Peer(0), 0), (1, Peer(0), 1), (5, Peer(1), 2)];
    assert_eq!(opened(&pair), expected);
}

/// The subscriber answers a PUBLISH whose data is under way already.
#[rstest]
fn a_priority_in_the_answer_to_a_publish(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::connected(version, limits(1000, 10_000, 10));
    let publish = PublishRequest::new(track("a"));
    let message = Message::Publish(publish);
    pair.control(Server, Local(0), message).unwrap();
    pair.write(Server, Local(0), begin(A, 0)).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(opened(&pair), [(128, Local(0), 0)]);
    let ok = PublishOk::default().with_params(PublishOkParameters::default().with_priority(7));
    pair.control(Client, Peer(0), Message::PublishOk(ok))
        .unwrap();
    pair.run(&mut Choices::default());
    if version == Draft22 {
        // There it is an update, which the application answers.
        let id = match &pair.take_events(Server)[..] {
            [
                ..,
                Event::Control {
                    request_id,
                    message: Message::RequestUpdate(_),
                },
            ] => *request_id,
            events => panic!("{events:?}"),
        };
        let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
        pair.control(Server, id, ok).unwrap();
    }
    assert_eq!(opened(&pair), [(7, Local(0), 0)]);
}

/// The Subgroup ID is that of the first object, so the place of the stream is
/// only known then.
#[rstest]
#[case::open(10)]
#[case::waiting(1)]
fn the_first_object_names_the_subgroup(
    #[values(Draft18, Draft22)] version: Version,
    #[case] credit: u64,
) {
    let mut pair = two_tracks(version, limits(1000, 10_000, credit), [5, 5]);
    let now = pair.now;
    let begin = |data_stream_id| TrackItem::BeginSubgroup {
        data_stream_id,
        group: 0,
        subgroup: SubgroupIdFormat::FirstObject,
        priority: None,
        options: BeginSubgroupOptions::default(),
    };
    let object = |data_stream_id, subgroup, id| {
        let header = ObjectHeader::new(0, id).with_subgroup(subgroup);
        TrackItem::BeginObject {
            data_stream_id,
            header,
            length: 0,
            at: now,
        }
    };
    for (stream, id) in [(A, 8), (B, 3)] {
        pair.write(Server, Peer(0), begin(stream)).unwrap();
        pair.write(Server, Peer(0), object(stream, id, id)).unwrap();
        pair.write(Server, Peer(0), object(stream, id, id + 1))
            .unwrap();
    }
    pair.give_credit(Server, 5);
    let subgroups = pair.priorities(Server).into_iter();
    let subgroups: Vec<_> = subgroups
        .filter_map(|priority| match priority {
            SendPriority::Data { rank, .. } => Some(rank.subgroup),
            _ => None,
        })
        .collect();
    let expected = if credit == 1 { [3, 8] } else { [8, 3] };
    assert_eq!(subgroups, expected);
}

// ---------------------------------------------------------------------------
// Sending

/// An application that writes only while it may, one object of this length per
/// group.
struct Writer {
    request_id: RequestId,
    stream: DataStreamId,
    missing: usize,
    piece: usize,
}

impl Writer {
    fn new(pair: &mut Pair, request_id: RequestId, id: u64, length: usize, piece: usize) -> Self {
        let stream = DataStreamId::new(id);
        let now = pair.now;
        let object = object(stream, id, 0, length as u64, now);
        pair.write(Server, request_id, begin(stream, id)).unwrap();
        pair.write(Server, request_id, object).unwrap();
        Self {
            request_id,
            stream,
            missing: length,
            piece,
        }
    }

    fn write(&mut self, pair: &mut Pair) -> bool {
        let is_unblocked = pair.end(Server).is_unblocked(self.request_id, self.stream);
        if self.missing == 0 || !is_unblocked {
            return false;
        }
        let len = self.piece.min(self.missing);
        let payload = payload(self.stream, &vec![b'x'; len]);
        if pair.write(Server, self.request_id, payload) == TOO_FAR_BEHIND {
            // The others were faster. It comes again.
            assert!(!pair.end(Server).is_unblocked(self.request_id, self.stream));
            return false;
        }
        self.missing -= len;
        if self.missing == 0 {
            let end = end_of_subgroup(self.stream);
            pair.write(Server, self.request_id, end).unwrap();
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slow {
    /// The peer allows no more streams.
    Credit,
    /// The application of the peer does not read.
    Reader,
    /// The network takes nothing.
    Writer,
}

/// The exit of phase 4: whoever is slow, nothing grows above its limit, and all
/// of it arrives when things move again.
#[rstest]
fn memory_stays_under_the_limits(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Slow::Credit, Slow::Reader, Slow::Writer)] slow: Slow,
    #[values(false, true)] late_written: bool,
) {
    const PER_STREAM: usize = 2_000;
    const PER_SESSION: usize = 9_000;
    const PIECE: usize = 300;
    const LENGTH: usize = 30_000;
    let credit = if slow == Slow::Credit { 1 } else { 100 };
    let options = limits(PER_STREAM, PER_SESSION, credit);
    let mut pair = two_tracks(version, options, [5, 5]);
    pair.split = 500;
    pair.window = if slow == Slow::Writer { 0 } else { 1_000 };
    pair.late_written = late_written;
    pair.set_reads(Client, slow != Slow::Reader);
    let mut choices = Choices::random(3);
    let mut writers = Vec::new();
    for id in 0..12 {
        let request_id = Peer(id % 2);
        writers.push(Writer::new(&mut pair, request_id, id, LENGTH, PIECE));
    }
    let mut most = (0, 0);
    let mut check = |pair: &mut Pair| {
        let sender = pair.end(Server).session.buffered_bytes().0;
        let receiver = pair.end(Client).session.buffered_bytes().1;
        most = (most.0.max(sender), most.1.max(receiver));
        assert!(sender <= PER_SESSION, "{sender}");
        // One piece for each stream comes on top.
        assert!(receiver <= PER_SESSION + 12 * (500 + 256), "{receiver}");
    };
    for _ in 0..3_000 {
        for writer in &mut writers {
            writer.write(&mut pair);
            check(&mut pair);
        }
        let is_stuck = slow == Slow::Writer;
        if !is_stuck {
            pair.step(&mut choices);
            check(&mut pair);
        }
    }
    let is_done = |writer: &Writer| writer.missing == 0;
    assert!(!writers.iter().any(is_done), "nothing was slow");

    pair.window = 1_000;
    pair.give_credit(Server, 100);
    pair.set_reads(Client, true);
    let mut idle = 0;
    while idle < 3 {
        let mut moved = false;
        for writer in &mut writers {
            moved |= writer.write(&mut pair);
        }
        moved |= pair.step(&mut choices);
        check(&mut pair);
        idle = if moved { 0 } else { idle + 1 };
    }
    for id in 0..2 {
        pair.write(Server, Peer(id), track_ended()).unwrap();
    }
    pair.run(&mut choices);
    for id in 0..2 {
        let received = pair.received(Client, Local(id));
        assert_eq!(received.done, Some(Done::TRACK_ENDED));
        assert_eq!(received.streams.len(), 6);
        for stream in received.streams {
            let count = stream.matches('x').count();
            assert!(count == LENGTH && stream.ends_with(" end"), "{count}");
        }
    }
    let used = if slow == Slow::Reader { most.1 } else { most.0 };
    assert!(used > PER_SESSION / 4, "{used}: the limits were never near");
    pair.assert_clean();
}

/// Two tracks with equal priorities both make progress, with little room for
/// both of them.
#[rstest]
fn equal_tracks_share_the_room(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(2_000, 3_000, 100), [5, 5]);
    pair.split = 100;
    pair.window = 200;
    let mut choices = Choices::random(5);
    // Many streams on one side, one on the other.
    let mut writers = Vec::new();
    for id in 0..8 {
        writers.push(Writer::new(&mut pair, Peer(0), id, 100_000, 200));
    }
    writers.push(Writer::new(&mut pair, Peer(1), 8, 100_000, 200));
    for _ in 0..3_000 {
        for writer in &mut writers {
            writer.write(&mut pair);
        }
        pair.step(&mut choices);
    }
    let sent = |writer: &Writer| 100_000 - writer.missing;
    let first: usize = writers[..8].iter().map(sent).sum();
    let second = sent(&writers[8]);
    assert!(first > 10_000 && second > 3_000, "{first}, {second}");
}

/// When the session is full, the room that is left is for the most important
/// stream.
#[rstest]
fn a_full_session_serves_the_most_important(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1_000, 1_000, 100), [9, 5]);
    pair.window = 0;
    let now = pair.now;
    let object = |stream| object(stream, 0, 0, 10_000, now);
    for (id, stream) in [(0, A), (0, B), (1, C), (0, D)] {
        pair.write(Server, Peer(id), begin(stream, 0)).unwrap();
        pair.write(Server, Peer(id), object(stream)).unwrap();
    }
    let all = [(Peer(0), A), (Peer(0), B), (Peer(1), C), (Peer(0), D)];
    assert_eq!(
        flow(&mut pair),
        all.map(|(id, stream)| (id, stream, Unblocked))
    );
    pair.write(Server, Peer(0), payload(A, &[0; 480])).unwrap();
    // That was half of it. As long as nobody else writes, it may go on.
    assert_eq!(flow(&mut pair), []);
    pair.write(Server, Peer(0), payload(B, &[0; 10])).unwrap();
    assert_eq!(flow(&mut pair), [(Peer(0), B, Blocked)]);
    pair.write(Server, Peer(1), payload(C, &[0; 100])).unwrap();
    assert_eq!(flow(&mut pair), []);
    pair.write(Server, Peer(0), payload(A, &[0; 1])).unwrap();
    assert_eq!(flow(&mut pair), [(Peer(0), A, Blocked)]);
    let buffered = pair
        .end(Server)
        .optional
        .iter()
        .filter(|event| matches!(event, Event::Buffered { send, .. } if *send >= 500));
    assert_eq!(buffered.count(), 1);
    // At the hard limit, nobody gets anything.
    let before = unsent(&mut pair);
    let result = pair.write(Server, Peer(1), payload(C, &[0; 450]));
    assert_eq!(result, TOO_FAR_BEHIND);
    assert_eq!(unsent(&mut pair), before);
    assert_eq!(flow(&mut pair), [(Peer(1), C, Blocked)]);
    pair.write(Server, Peer(0), payload(D, &[0; 1])).unwrap();
    assert_eq!(flow(&mut pair), [(Peer(0), D, Blocked)]);
    // It is the first one that goes on, before there is room for all.
    pair.split = 10;
    while unsent(&mut pair) >= 500 {
        assert_eq!(flow(&mut pair), []);
        pair.step(&mut Choices::default());
    }
    assert_eq!(flow(&mut pair), [(Peer(1), C, Unblocked)]);
    pair.run(&mut Choices::default());
    let mut rest = flow(&mut pair);
    rest.sort_by_key(|(_, stream, _)| *stream);
    assert_eq!(rest, [A, B, D].map(|stream| (Peer(0), stream, Unblocked)));
    let buffered = pair.end(Server).optional.iter();
    let buffered = buffered.filter(|event| matches!(event, Event::Buffered { .. }));
    assert_eq!(buffered.count(), 2, "it was full once");
    pair.write(Server, Peer(1), payload(C, &[0; 450])).unwrap();
}

/// Only a little of a large object is in the transport, so another stream can
/// still go first.
#[rstest]
fn the_transport_gets_little_at_a_time(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    pair.window = 0;
    let now = pair.now;
    let length = 1_000_000;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, length, now))
        .unwrap();
    // One that is larger than all limits is taken if nothing waits before it.
    let payload = payload(A, &vec![0; length as usize]);
    pair.write(Server, Peer(0), payload).unwrap();
    assert_eq!(pair.last_written(Server).len(), MAX_IN_TRANSPORT);
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let items = pair.take_data(Client);
    let sizes = items.iter().map(|data| match &data.item {
        TrackItem::ObjectPayload { payload, .. } => payload.len(),
        _ => 0,
    });
    assert_eq!(sizes.sum::<usize>(), length as usize);
    pair.assert_clean();
}

/// A transport that reports nonsense, or nothing at all, does no harm.
#[rstest]
fn strange_reports_of_the_transport(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.give_credit();
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.take_actions();
    solo.write(Peer(0), begin(A, 0)).unwrap();
    let TransportAction::CreateUniStream { stream_id, .. } = solo.actions[0] else {
        panic!("{:?}", solo.actions);
    };
    let header = solo.written(stream_id).0.len();
    let unsent = |solo: &Solo| solo.end.session.buffered_bytes().0;
    assert_eq!(unsent(&solo), header);
    for total in [1, 0, 1, u64::MAX, 0] {
        solo.input(TransportInput::Written { stream_id, total });
        let expected = if total == u64::MAX || unsent(&solo) == 0 {
            0
        } else {
            header - 1
        };
        assert_eq!(unsent(&solo), expected);
    }
    let unknown = StreamId::Local(77);
    solo.input(TransportInput::Written {
        stream_id: unknown,
        total: 5,
    });
    solo.assert_open();
    // Streams that are never acknowledged do not fill the memory.
    solo.write(Peer(0), end_of_subgroup(A)).unwrap();
    solo.input(TransportInput::UniStreamCredit { additional: 2_000 });
    solo.end.uni_credit += 2_000;
    for id in 0..2 * MAX_PENDING as u64 {
        let stream = DataStreamId::new(100 + id);
        solo.write(Peer(0), begin(stream, id)).unwrap();
        solo.write(Peer(0), end_of_subgroup(stream)).unwrap();
    }
    assert!(unsent(&solo) <= 8 * MAX_PENDING, "{}", unsent(&solo));
}

/// `Peer(0)` has A and B, `Peer(1)` has C, all of them with an object of 10,000
/// bytes. The transport takes nothing.
fn three_streams(version: Version, per_stream: usize, per_session: usize) -> Pair {
    let mut pair = two_tracks(version, limits(per_stream, per_session, 100), [5, 5]);
    pair.window = 0;
    let now = pair.now;
    for (id, stream) in [(0, A), (0, B), (1, C)] {
        let object = object(stream, 0, 0, 10_000, now);
        pair.write(Server, Peer(id), begin(stream, 0)).unwrap();
        pair.write(Server, Peer(id), object).unwrap();
    }
    flow(&mut pair);
    pair
}

fn fill(pair: &mut Pair, id: u64, stream: DataStreamId, len: usize) {
    let payload = payload(stream, &vec![0; len]);
    pair.write(Server, Peer(id), payload).unwrap();
}

/// So that it does not go back and forth.
#[rstest]
fn a_stream_goes_on_at_a_quarter(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = three_streams(version, 1_000, 100_000);
    fill(&mut pair, 0, A, 300);
    assert_eq!(flow(&mut pair), []);
    fill(&mut pair, 0, A, 300);
    assert_eq!(flow(&mut pair), [(Peer(0), A, Blocked)]);
    pair.split = 10;
    let mut left = unsent(&mut pair);
    while flow(&mut pair).is_empty() {
        left = unsent(&mut pair);
        pair.step(&mut Choices::default());
    }
    let others = 2 * 12;
    assert!((250..250 + others + 10).contains(&left), "{left}");
}

/// The rest of the room goes to the next stream when the first has enough, when
/// it ends, and when its data has left.
#[rstest]
fn the_rest_of_the_room_goes_round(
    #[values(Draft18, Draft22)] version: Version,
    #[values("has enough", "ends", "resets")] what: &str,
) {
    let mut pair = three_streams(version, 1_200, 2_000);
    fill(&mut pair, 0, A, 590);
    fill(&mut pair, 1, C, 450);
    // The session is half full. C has the rest, so B must wait.
    fill(&mut pair, 0, B, 1);
    assert_eq!(flow(&mut pair), [(Peer(0), B, Blocked)]);
    match what {
        "has enough" => fill(&mut pair, 1, C, 200),
        "resets" => {
            let reset = TrackItem::Reset {
                data_stream_id: C,
                code: CANCELLED,
            };
            fill(&mut pair, 0, A, 200); // Still half full without C.
            fill(&mut pair, 0, B, 300);
            flow(&mut pair);
            pair.write(Server, Peer(1), reset).unwrap();
        }
        _ => {
            // Its payload is not complete, so it cannot end. Another one can.
            let last = DataStreamId::new(9);
            let now = pair.now;
            let object = object(last, 1, 0, 5, now);
            pair.write(Server, Peer(1), begin(last, 1)).unwrap();
            pair.write(Server, Peer(1), object).unwrap();
            assert_eq!(flow(&mut pair), []);
            fill(&mut pair, 1, C, 200);
            let next = flow(&mut pair);
            assert_eq!(next[0], (Peer(1), C, Blocked));
            assert_eq!(next[1], (Peer(0), B, Unblocked), "it has waited for longer");
            return;
        }
    }
    let next = flow(&mut pair);
    assert!(next.contains(&(Peer(0), B, Unblocked)), "{next:?}");
}

/// A stream that has ended for the application needs no room, however much of it
/// waits.
#[rstest]
fn an_ended_stream_gives_its_room_away(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(100_000, 40_000, 100), [5, 5]);
    pair.window = 0;
    let now = pair.now;
    for (id, stream, length) in [(0, A, 25_000), (1, C, 500)] {
        let object = object(stream, 0, 0, length, now);
        pair.write(Server, Peer(id), begin(stream, 0)).unwrap();
        pair.write(Server, Peer(id), object).unwrap();
    }
    flow(&mut pair);
    fill(&mut pair, 0, A, 25_000);
    fill(&mut pair, 1, C, 300); // More than its share.
    assert_eq!(flow(&mut pair), [(Peer(1), C, Blocked)]);
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    assert_eq!(flow(&mut pair), [(Peer(1), C, Unblocked)]);
}

/// Who had the rest of the room the last time does not matter.
#[rstest]
fn the_room_is_free_again(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = three_streams(version, 10_000, 2_000);
    fill(&mut pair, 0, A, 1_100);
    pair.window = u64::MAX;
    pair.run(&mut Choices::default());
    assert_eq!(unsent(&mut pair), 0);
    pair.window = 0;
    fill(&mut pair, 1, C, 1_100);
    assert_eq!(flow(&mut pair), []);
    fill(&mut pair, 0, A, 100);
    assert_eq!(flow(&mut pair), [(Peer(0), A, Blocked)]);
}

/// Subscription 0 has a stream for each object, and subscription 1 has one for all. What each has
/// in the transport or waits for it decides what the network can carry.
#[rstest]
fn a_track_with_little_goes_on(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(64_000, 640_000, 1_000), [5, 5]);
    pair.window = 0;
    let now = pair.now;
    let mut last = 0;
    let publish = |pair: &mut Pair, id: u64| {
        let stream = DataStreamId::new(100 + id);
        pair.write(Server, Peer(0), begin(stream, id)).unwrap();
        let unblocked = (Peer(0), stream, Unblocked);
        let may_write = flow(pair).contains(&unblocked);
        if may_write {
            let object = object(stream, id, 0, 5_000, now);
            pair.write(Server, Peer(0), object).unwrap();
            fill(pair, 0, stream, 5_000);
            pair.write(Server, Peer(0), end_of_subgroup(stream))
                .unwrap();
        }
        may_write
    };
    while publish(&mut pair, last) {
        last += 1;
    }
    // It has not used up what is left.
    let full = unsent(&mut pair);
    assert!((320_000..330_000).contains(&full), "{full}");
    let long = object(C, 0, 0, 1_000_000, now);
    pair.write(Server, Peer(1), begin(C, 0)).unwrap();
    pair.write(Server, Peer(1), long).unwrap();
    assert_eq!(flow(&mut pair), [(Peer(1), C, Unblocked)]);
    fill(&mut pair, 1, C, 2_000);
    assert_eq!(flow(&mut pair), []);
    // Here the first ones come first, and there is room for them, but it is not their turn.
    assert!(!publish(&mut pair, last + 1));
}

/// The newest group does not wait for all the older ones.
#[rstest]
fn the_first_stream_of_a_track_may_use_the_reserve(
    #[values(Draft18, Draft22)] version: Version,
    #[values(GroupOrder::OldestFirst, GroupOrder::NewestFirst)] order: GroupOrder,
) {
    let mut params = with_priority(5);
    params.group_order = Some(order);
    let mut pair = Pair::subscribed_with(version, limits(64_000, 640_000, 1_000), params);
    pair.window = 0;
    let now = pair.now;
    for id in 0.. {
        let stream = DataStreamId::new(100 + id);
        pair.write(Server, Peer(0), begin(stream, id)).unwrap();
        if !flow(&mut pair).contains(&(Peer(0), stream, Unblocked)) {
            break;
        }
        let object = object(stream, id, 0, 5_000, now);
        pair.write(Server, Peer(0), object).unwrap();
        fill(&mut pair, 0, stream, 5_000);
        pair.write(Server, Peer(0), end_of_subgroup(stream))
            .unwrap();
    }
    // In both cases something is left for others.
    let expected = match order {
        GroupOrder::NewestFirst => 480_000..490_000,
        _ => 320_000..330_000,
    };
    let full = unsent(&mut pair);
    assert!(expected.contains(&full), "{full}");
}

/// Streams that wait for the network do not use up all the credit.
#[rstest]
fn a_track_leaves_credit_for_others(
    #[values(Draft18, Draft22)] version: Version,
    #[values((20, 16), (100, 50))] credit_and_busy: (u64, usize),
) {
    let (credit, busy) = credit_and_busy;
    let mut pair = two_tracks(version, limits(64_000, 640_000, credit), [5, 5]);
    pair.window = 0;
    let before = opened(&pair).len();
    for id in 0..200 {
        let stream = DataStreamId::new(100 + id);
        pair.write(Server, Peer(0), begin(stream, id)).unwrap();
    }
    assert_eq!(opened(&pair).len() - before, busy);
    pair.write(Server, Peer(1), begin(C, 0)).unwrap();
    assert_eq!(opened(&pair).len() - before, busy + 1);
    // What the network has taken does not count. The control stream has used one credit.
    pair.window = u64::MAX;
    pair.run(&mut Choices::default());
    assert_eq!(opened(&pair).len() as u64, credit - 1);
}

/// The subscriber changes its mind while the streams wait for room.
#[rstest]
fn a_new_priority_for_blocked_streams(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = three_streams(version, 1_200, 2_000);
    let last = DataStreamId::new(9);
    let now = pair.now;
    let object = object(last, 0, 0, 1_000, now);
    pair.write(Server, Peer(1), begin(last, 0)).unwrap();
    pair.write(Server, Peer(1), object).unwrap();
    flow(&mut pair);
    fill(&mut pair, 0, A, 400);
    fill(&mut pair, 1, last, 580);
    fill(&mut pair, 1, C, 1);
    fill(&mut pair, 0, B, 1);
    let waiting = [(Peer(1), C, Blocked), (Peer(0), B, Blocked)];
    assert_eq!(flow(&mut pair), waiting);
    let params = RequestUpdateParameters::default().with_priority(200);
    let message = Message::RequestUpdate(RequestUpdate::new(Local(1), params));
    pair.control(Client, Local(2), message).unwrap();
    // Only the requests move on, not the data.
    pair.pump_requests();
    let ok = Message::RequestUpdateOk(RequestUpdateOk::default());
    pair.control(Server, Peer(2), ok).unwrap();
    // C was first, but now B is more important.
    let next = flow(&mut pair);
    // And the one that had the rest of the room has to stop.
    let expected = [(Peer(0), B, Unblocked), (Peer(1), last, Blocked)];
    assert_eq!(next, expected);
}

/// What only the transport still has takes room too, until it is gone.
#[rstest]
fn ended_streams_make_room(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_written: bool,
) {
    let settings = MoQSettings::default()
        .with_buffering_thresholds(BufferingThresholds::default().with_per_session_send(200));
    let setup = Setup::default();
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Server, quic, setup.clone(), settings).unwrap();
    solo.uni(
        CONTROL,
        &super::moq_session_test_common::setup(version, setup),
        false,
    );
    solo.give_credit();
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.take_actions();
    let now = solo.now;
    solo.write(Peer(0), begin(A, 0)).unwrap();
    let TransportAction::CreateUniStream { stream_id, .. } = solo.actions[0] else {
        panic!("{:?}", solo.actions);
    };
    solo.write(Peer(0), begin(B, 1)).unwrap();
    solo.write(Peer(0), object(B, 1, 0, 100, now)).unwrap();
    solo.write(Peer(0), object(A, 0, 0, 180, now)).unwrap();
    solo.write(Peer(0), payload(A, &[0; 180])).unwrap();
    solo.write(Peer(0), end_of_subgroup(A)).unwrap();
    assert!(solo.written(stream_id).1);
    let result = solo.write(Peer(0), payload(B, &[0; 50]));
    assert_eq!(result, TOO_FAR_BEHIND);
    solo.end.events.clear();
    solo.input(if is_written {
        TransportInput::Written {
            stream_id,
            total: 1_000,
        }
    } else {
        TransportInput::Finished { stream_id }
    });
    let unblocked = Event::FlowControl {
        request_id: Peer(0),
        data_stream_id: B,
        state: Unblocked,
    };
    assert_eq!(solo.end.events, [unblocked]);
    // The peer does not want what it may have already.
    solo.write(Peer(0), payload(B, &[0; 100])).unwrap();
    solo.write(Peer(0), end_of_subgroup(B)).unwrap();
    solo.take_actions();
    let stream_id = match stream_id {
        StreamId::Local(id) => StreamId::Local(id + 1),
        StreamId::Peer(_) => unreachable!(),
    };
    let code = CANCELLED;
    solo.input(TransportInput::StopSending { stream_id, code });
    let reset = TransportAction::ResetStream { stream_id, code };
    assert_eq!(solo.take_actions(), [reset]);
}

/// Properties count as well.
#[rstest]
fn the_limit_holds_for_properties(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1_000, 100_000, 1), [5, 5]);
    let now = pair.now;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 600, now))
        .unwrap();
    fill(&mut pair, 0, A, 600);
    let mut header = ObjectHeader::new(0, 1).with_subgroup(0);
    let property = PropertyValue::Bytes(vec![0; 500].into());
    header.extensions = encode_properties([(property::IMMUTABLE_PROPERTIES, property)]).unwrap();
    let item = TrackItem::BeginObject {
        data_stream_id: A,
        header,
        length: 0,
        at: now,
    };
    assert_eq!(pair.write(Server, Peer(0), item), TOO_FAR_BEHIND);
}

// ---------------------------------------------------------------------------
// Receiving

/// Nothing waits for the application, so no `poll_read` lets the stream go on.
#[rstest]
fn resuming_a_stream_with_nothing_to_read(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, limits(1_000, 10_000, 100));
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.run(&mut Choices::default());
    pause(&mut pair, 0, Blocked).unwrap();
    assert_eq!(pair.pauses, 1);
    let now = pair.now;
    pair.write(Server, Peer(0), object(A, 0, 0, 0, now))
        .unwrap();
    pair.run(&mut Choices::default());
    let received = |pair: &mut Pair| pair.received(Client, Local(0)).streams;
    assert_eq!(received(&mut pair), ["group 0:"]);
    pause(&mut pair, 0, Unblocked).unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(received(&mut pair), ["group 0: 0/0"]);
}

/// The session says once that it is full, and once that it is not.
#[rstest]
fn a_full_receiver_is_reported(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, limits(100_000, 1_500, 100));
    pair.set_reads(Client, false);
    pair.split = 100;
    let now = pair.now;
    for stream in [A, B] {
        pair.write(Server, Peer(0), begin(stream, stream.0))
            .unwrap();
        let object = object(stream, stream.0, 0, 900, now);
        pair.write(Server, Peer(0), object).unwrap();
        fill(&mut pair, 0, stream, 900);
    }
    pair.run(&mut Choices::default());
    let buffered = |pair: &mut Pair| {
        let events = pair.end(Client).optional.iter();
        let events = events.filter(|event| matches!(event, Event::Buffered { .. }));
        events.count()
    };
    assert_eq!(buffered(&mut pair), 1);
    // One item at a time, down to nothing.
    let end = pair.end(Client);
    let mut free = 0;
    while end.session.poll_read().is_some() {
        while let Some(event) = end.session.poll_event() {
            if let Event::Buffered { receive, .. } = event.message {
                free += 1;
                assert!((500..=750).contains(&receive), "{receive}");
            }
        }
    }
    assert_eq!(free, 1);
}

fn pause(pair: &mut Pair, id: u64, state: FlowControlState) -> Result<(), Error> {
    let request_id = Local(id);
    pair.command(Client, Command::FlowControl { request_id, state })
}

/// One group with one object, and the stream ends.
fn send_group(pair: &mut Pair, id: u64, stream: u64, text: &str) {
    let now = pair.now;
    let data_stream_id = DataStreamId::new(stream);
    let items = [
        begin(data_stream_id, stream),
        object(data_stream_id, stream, 0, text.len() as u64, now),
        payload(data_stream_id, text.as_bytes()),
        end_of_subgroup(data_stream_id),
    ];
    for item in items {
        pair.write(Server, Peer(id), item).unwrap();
    }
}

/// The application takes no data of one subscription. The other one goes on.
#[rstest]
fn the_application_pauses_a_subscription(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1_000, 10_000, 100), [5, 5]);
    let mut choices = Choices::default();
    send_group(&mut pair, 0, 1, "early");
    pair.set_reads(Client, false);
    pair.run(&mut choices);
    // It covers what is here already.
    pause(&mut pair, 0, Blocked).unwrap();
    pause(&mut pair, 0, Blocked).unwrap();
    pair.set_reads(Client, true);
    pair.split = 6; // Otherwise the end is there at once.
    send_group(&mut pair, 0, 2, "late");
    send_group(&mut pair, 1, 3, "other");
    let now = pair.now;
    pair.write(Server, Peer(0), datagram(9, 0, "d", now))
        .unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut choices);
    assert_eq!(pair.received(Client, Local(0)), Received::default());
    let other = Received::new(&["group 3: 0/5 other end"], &[]);
    assert_eq!(pair.received(Client, Local(1)), other);
    // The new stream was not read at all.
    assert_eq!(pair.pauses, 1);
    assert!(pair.end(Client).session.buffered_bytes().1 < 1_000);

    pair.wait(Duration::from_secs(1));
    pause(&mut pair, 0, Unblocked).unwrap();
    pause(&mut pair, 0, Unblocked).unwrap();
    pair.run(&mut choices);
    let streams = ["group 1: 0/5 early end", "group 2: 0/4 late end"];
    let expected = Received::new(&streams, &["9/0 d"]).done(Done::TRACK_ENDED);
    assert_eq!(pair.received(Client, Local(0)), expected);
    // Now it has ended.
    assert_eq!(pause(&mut pair, 0, Blocked), Err(Error::UnknownId));
    pair.cancel(Client, Local(1)).unwrap();
    pair.run(&mut choices);
    pair.wait(Duration::from_secs(2));
    pair.assert_clean();
}

/// The end waits too, so the name is still taken.
#[rstest]
fn the_end_of_a_paused_subscription(
    #[values(Draft18, Draft22)] version: Version,
    #[values("closes", "cancels", "goes on")] what: &str,
) {
    let mut pair = Pair::subscribed(version, limits(1_000, 10_000, 100));
    pause(&mut pair, 0, Blocked).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    pair.wait(Duration::from_secs(5));
    assert_eq!(pair.received(Client, Local(0)).done, None);
    let result = pair.control(Client, Local(0), subscribe_to("c"));
    assert_eq!(result, Err(Error::IdInUse));
    if what == "cancels" {
        pair.cancel(Client, Local(0)).unwrap();
        pair.assert_clean();
        assert_eq!(pair.received(Client, Local(0)), Received::default());
        return;
    } else if what == "closes" {
        // Then the application gets all of it.
        let code = SessionCloseErrorCode::NO_ERROR;
        let reason = String::new();
        pair.command(Server, Command::Close { code, reason })
            .unwrap();
        pair.run(&mut Choices::default());
        assert!(pair.end(Client).closed().is_some());
    } else {
        pause(&mut pair, 0, Unblocked).unwrap();
        pair.run(&mut Choices::default());
        pair.assert_clean();
    }
    let done = pair.received(Client, Local(0)).done;
    assert_eq!(done, Some(Done::TRACK_ENDED));
}

/// A subscription holds at most as many datagrams as its limit allows.
#[rstest]
fn datagrams_of_a_paused_subscription(#[values(Draft18, Draft22)] version: Version) {
    let mut options = limits(1_000, 100_000, 100);
    options.settings.buffering_thresholds.per_request_receive = 1_000;
    let mut pair = two_tracks(version, options, [5, 5]);
    pause(&mut pair, 0, Blocked).unwrap();
    let now = pair.now;
    for id in 0..100 {
        for request in 0..2 {
            let datagram = datagram(id, 0, &"x".repeat(100), now);
            pair.write(Server, Peer(request), datagram).unwrap();
        }
    }
    pair.run(&mut Choices::default());
    let held = pair.end(Client).session.buffered_bytes().1;
    assert!((1_000..1_500).contains(&held), "{held}");
    assert_eq!(pair.received(Client, Local(1)).datagrams.len(), 100);
}

/// Cancelling throws away what waits, and lets the transport read again.
#[rstest]
fn cancelling_a_paused_subscription(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = two_tracks(version, limits(1_000, 10_000, 100), [5, 5]);
    let now = pair.now;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 10, now))
        .unwrap();
    pair.run(&mut Choices::default());
    pause(&mut pair, 0, Blocked).unwrap();
    pair.write(Server, Peer(0), payload(A, b"0123456789"))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.cancel(Client, Local(0)).unwrap();
    pair.cancel(Client, Local(1)).unwrap();
    pair.run(&mut Choices::default());
    pair.wait(Duration::from_secs(5));
    pair.run(&mut Choices::default());
    pair.assert_clean();
}

#[rstest]
fn mistakes_with_flow_control(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, limits(1_000, 10_000, 100));
    assert_eq!(pause(&mut pair, 9, Blocked), Err(Error::UnknownId));
    let update = RequestUpdate::new(Local(0), new_priority(1));
    let message = Message::RequestUpdate(update);
    pair.control(Client, Local(1), message).unwrap();
    let result = pause(&mut pair, 1, Blocked);
    assert!(is_api_error(&result.unwrap_err()));
    let of_server = Command::FlowControl {
        request_id: Peer(0),
        state: Blocked,
    };
    let result = pair.command(Server, of_server);
    assert!(is_api_error(&result.unwrap_err()));
    let complete = |request_id, at| Command::SubgroupComplete {
        request_id,
        data_stream_id: A,
        at,
    };
    let now = pair.now;
    let result = pair.command(Client, complete(Local(0), now));
    assert_eq!(result, Err(Error::UnknownId), "it has no such stream");
    let result = pair.command(Server, complete(Peer(0), now));
    assert_eq!(result, Err(Error::UnknownId));
}

/// At draft 22, two subscriptions to one track may share the alias. As long as
/// one of them reads, the stream goes on.
#[test]
fn pausing_one_of_two_that_share_a_stream() {
    let mut solo = Solo::connected(Draft22, Client);
    solo.give_credit();
    let state = |solo: &mut Solo, id, state| {
        let request_id = Local(id);
        solo.command(Command::FlowControl { request_id, state })
            .unwrap();
    };
    for id in 0..2 {
        solo.take_actions();
        solo.control(Local(id), subscribe_to("a")).unwrap();
        let stream = created(&solo.take_actions());
        let frame = Frame::SubscribeOk {
            track_alias: 7,
            subscribe_ok: SubscribeOk::default(),
        };
        let request = FrameType::Subscribe;
        solo.data(stream, &encoded_on(Draft22, request, false, frame), false);
    }
    state(&mut solo, 0, Blocked);
    solo.take_actions();
    let stream_id = StreamId::Peer(50);
    let readable = |enabled| TransportAction::SetReadable { stream_id, enabled };
    solo.uni(stream_id, &subgroup(), false);
    assert_eq!(solo.take_actions(), []);
    let all = [(0, ""), (1, "group 0: 0/1 a")];
    let received = |solo: &Solo, id| {
        let received = Received::of(&solo.end.data, Local(id));
        received.streams.first().cloned().unwrap_or_default()
    };
    assert_eq!(
        all.map(|(id, _)| received(&solo, id)),
        all.map(|(_, text)| text)
    );
    state(&mut solo, 1, Blocked);
    assert_eq!(solo.take_actions(), [readable(false)]);
    // A third one joins, and wants the rest.
    state(&mut solo, 0, Unblocked);
    assert_eq!(solo.take_actions(), [readable(true)]);
    assert_eq!(received(&solo, 0), "group 0: 0/1 a");
    state(&mut solo, 0, Blocked);
    assert_eq!(solo.take_actions(), [readable(false)]);
    solo.control(Local(2), subscribe_to("a")).unwrap();
    let stream = created(&solo.take_actions());
    let frame = Frame::SubscribeOk {
        track_alias: 7,
        subscribe_ok: SubscribeOk::default(),
    };
    let request = FrameType::Subscribe;
    solo.data(stream, &encoded_on(Draft22, request, false, frame), false);
    assert_eq!(solo.take_actions(), [readable(true)]);
}
