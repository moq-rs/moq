//! Fills: what was published before the subscription (3.4). Draft 18 has FETCH for that
//! (10.12.2), and our application does not see the difference.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use crate::compat18::JoiningStart;
use crate::filter::{LocationFilter, SubscribeRange, to_fetch_range};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{
    ControlMessage, FetchOk, RequestError, RequestUpdate, RequestUpdateOk, SubscribeOk,
    SubscribeRequest,
};
use crate::object::{DataStreamId, TrackItem};
use crate::parameter::{
    FetchParameters, FillParameters, GroupOrder, RequestUpdateParameters, SubscribeParameters,
};
use crate::session::joining_fetch::MAX_JOINING_FETCHES;
use crate::track::AbsoluteLocation;
use crate::transport::{SendPriority, StreamId, TransportAction, TransportInput};
use crate::{Error, Event, RequestId, Role, TrackData, Version};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

/// Objects in each group of the track of `Publisher`.
const PER_GROUP: u64 = 3;

fn next(location: AbsoluteLocation) -> AbsoluteLocation {
    if location.object + 1 < PER_GROUP {
        at(location.group, location.object + 1)
    } else {
        at(location.group + 1, 0)
    }
}

/// All objects of the track between the two, which count.
fn objects(start: AbsoluteLocation, end: AbsoluteLocation) -> Vec<AbsoluteLocation> {
    let mut all = std::iter::successors(Some(start), |location| Some(next(*location)));
    let mut objects = Vec::new();
    while let Some(location) = all.next().filter(|location| *location <= end) {
        objects.push(location);
    }
    objects
}

/// An application that publishes `track("a")`, and has all of its objects.
struct Publisher {
    largest: Option<AbsoluteLocation>,
    /// Subscriptions that are accepted, and their filters.
    live: Vec<(RequestId, LocationFilter)>,
    /// Streams of the current group.
    groups: BTreeMap<RequestId, (DataStreamId, u64)>,
    next_stream: u64,
    /// Events that were looked at.
    seen: usize,
}

impl Publisher {
    fn new(largest: Option<AbsoluteLocation>) -> Self {
        Self {
            largest,
            live: Vec::new(),
            groups: BTreeMap::new(),
            next_stream: 0,
            seen: 0,
        }
    }

    fn stream(&mut self) -> DataStreamId {
        self.next_stream += 1;
        DataStreamId::new(self.next_stream)
    }

    fn write_range(
        &mut self,
        pair: &mut Pair,
        id: RequestId,
        begin: TrackItem,
        range: SubscribeRange,
    ) {
        let now = pair.now;
        let stream = begin.data_stream_id().unwrap();
        pair.write(Server, id, begin).unwrap();
        for location in objects(range.start, range.end) {
            let item = object(stream, location.group, location.object, 0, now);
            pair.write(Server, id, item).unwrap();
        }
        let end = TrackItem::EndOfFetch {
            data_stream_id: stream,
        };
        pair.write(Server, id, end).unwrap();
    }

    /// Answers whatever has come.
    fn serve(&mut self, pair: &mut Pair) {
        while let Some(event) = pair.end(Server).events.get(self.seen).cloned() {
            self.seen += 1;
            let Event::Control {
                request_id: id,
                message,
            } = event
            else {
                continue;
            };
            match message {
                Message::Subscribe(subscribe) => {
                    let ok = SubscribeOk {
                        largest: self.largest,
                        ..SubscribeOk::default()
                    };
                    pair.control(Server, id, Message::SubscribeOk(ok)).unwrap();
                    let filter = subscribe.params.filter.unwrap_or(LocationFilter::None);
                    self.live.push((id, filter));
                    if let Some(fill) = subscribe.params.fill {
                        self.fill(pair, id, None, fill.filter.unwrap_or(filter));
                    }
                }
                Message::RequestUpdate(update) => {
                    let ok = RequestUpdateOk {
                        largest: self.largest,
                        ..RequestUpdateOk::default()
                    };
                    let ok = Message::RequestUpdateOk(ok);
                    pair.control(Server, id, ok).unwrap();
                    if let Some(fill) = update.params.fill {
                        let filter = fill.filter.unwrap();
                        self.fill(pair, update.existing_request_id, Some(id), filter);
                    }
                }
                Message::Fetch(fetch) => {
                    let filter = fetch.params.filter.unwrap();
                    let Some(range) = to_fetch_range(filter, self.largest) else {
                        let error = refused(RequestErrorCode::INVALID_RANGE);
                        pair.control(Server, id, error).unwrap();
                        continue;
                    };
                    let ok = Message::FetchOk(FetchOk::new(range.end, false));
                    pair.control(Server, id, ok).unwrap();
                    let data_stream_id = self.stream();
                    let begin = TrackItem::BeginFetch { data_stream_id };
                    self.write_range(pair, id, begin, range);
                }
                message => panic!("{message:?}"),
            }
        }
    }

    fn fill(
        &mut self,
        pair: &mut Pair,
        id: RequestId,
        update: Option<RequestId>,
        filter: LocationFilter,
    ) {
        if let Some(range) = to_fetch_range(filter, self.largest) {
            let data_stream_id = self.stream();
            let begin = TrackItem::BeginFill {
                data_stream_id,
                update,
            };
            self.write_range(pair, id, begin, range);
        }
    }

    /// The next object of the track, for all that are there.
    fn publish(&mut self, pair: &mut Pair) {
        let now = pair.now;
        let location = self.largest.map_or(at(0, 0), next);
        self.largest = Some(location);
        for (id, _) in self.live.clone() {
            let open = self.groups.get(&id).copied();
            let stream = match open {
                Some((stream, group)) if group == location.group => stream,
                _ => {
                    if let Some((stream, _)) = open {
                        pair.write(Server, id, end_of_subgroup(stream)).unwrap();
                    }
                    let stream = self.stream();
                    self.groups.insert(id, (stream, location.group));
                    let mut begin = begin(stream, location.group);
                    if let TrackItem::BeginSubgroup { options, .. } = &mut begin {
                        options.begins_with_first_object = location.object == 0;
                    }
                    pair.write(Server, id, begin).unwrap();
                    stream
                }
            };
            let item = object(stream, location.group, location.object, 0, now);
            pair.write(Server, id, item).unwrap();
        }
    }

    fn finish(&mut self, pair: &mut Pair) {
        for (id, _) in std::mem::take(&mut self.live) {
            if let Some((stream, _)) = self.groups.remove(&id) {
                pair.write(Server, id, end_of_subgroup(stream)).unwrap();
            }
            pair.write(Server, id, track_ended()).unwrap();
        }
    }
}

fn locations(data: &[TrackData]) -> Vec<AbsoluteLocation> {
    let location = |data: &TrackData| match &data.item {
        TrackItem::BeginObject { header, .. } => Some(at(header.group, header.id)),
        _ => None,
    };
    let mut locations: Vec<_> = data.iter().filter_map(location).collect();
    locations.sort();
    locations
}

/// 3.4: "each object exactly once" is the filter Next Object with a fill of what was before.
fn subscribe_with_fill(start: LocationFilter) -> Message {
    let mut subscribe = SubscribeRequest::new(track("a"))
        .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject));
    let fill = FillParameters::default().with_filter(start);
    subscribe.params.fill = Some(fill);
    Message::Subscribe(subscribe)
}

/// What a subscriber gets that comes late, whatever the order. It is the same application
/// at both versions.
#[rstest]
fn a_late_subscriber_gets_everything_once(
    #[values(Draft18, Draft22)] version: Version,
    #[values(None, Some(at(0, 0)), Some(at(2, 1)))] largest: Option<AbsoluteLocation>,
    #[values(
        (LocationFilter::None, at(0, 0)),
        (LocationFilter::AbsoluteStart(at(1, 1)), at(1, 1)),
        (LocationFilter::RelativeStart(1), at(0, 0)),
    )]
    fill: (LocationFilter, AbsoluteLocation),
) {
    let (filter, start) = fill;
    for_random_orders(150, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.take_events(Server);
        pair.split = [0, 1, 7][choices.next(3)];
        pair.late_written = choices.next(2) == 0;
        let mut publisher = Publisher::new(largest);
        pair.control(Client, Local(0), subscribe_with_fill(filter))
            .unwrap();
        let mut left = 5;
        loop {
            publisher.serve(&mut pair);
            if left > 0 && choices.next(4) == 0 {
                publisher.publish(&mut pair);
                left -= 1;
            }
            if !pair.step(choices) && left == 0 {
                break;
            }
        }
        publisher.serve(&mut pair);
        publisher.finish(&mut pair);
        pair.run(choices);
        let last = publisher.largest.unwrap();
        // The application has seen no FETCH.
        let events = pair.take_events(Client);
        let [
            Event::Control {
                request_id: Local(0),
                message: Message::SubscribeOk(ok),
            },
        ] = &events[..]
        else {
            panic!("{events:?}");
        };
        // Nothing is missing, and nothing comes twice. A fill can only begin at what was
        // there when the subscription began.
        let first = match ok.largest {
            None => at(0, 0),
            Some(largest) if filter == LocationFilter::RelativeStart(1) => at(largest.group, 0),
            Some(largest) => start.min(next(largest)),
        };
        let received = locations(&pair.end(Client).data);
        assert_eq!(received, objects(first, last));
        let done = pair.received(Client, Local(0)).done;
        assert_eq!(done, Some(Done::TRACK_ENDED));
        pair.assert_clean();
    });
}

/// The fill has a name of its own, and begins behind the answer.
#[rstest]
fn a_fill_in_every_order(#[values(Draft18, Draft22)] version: Version) {
    for_every_order(|choices| {
        let mut pair = Pair::connected(version, Options::default());
        let mut publisher = Publisher::new(Some(at(0, 1)));
        let subscribe = subscribe_with_fill(LocationFilter::None);
        pair.control(Client, Local(0), subscribe).unwrap();
        pair.run(&mut Choices::default());
        publisher.serve(&mut pair);
        while pair.step(choices) {
            publisher.serve(&mut pair);
        }
        let received = pair.received(Client, Local(0));
        let expected = Received::new(&["fill: 0.0/0 0.1/0 end"], &[]);
        assert_eq!(received, expected);
        assert_eq!(pair.take_events(Client).len(), 1);
        publisher.finish(&mut pair);
        pair.run(&mut Choices::default());
        pair.assert_clean();
    });
}

/// 3.4: no stream, and nobody waits for one.
#[rstest]
fn nothing_to_fill(#[values(Draft18, Draft22)] version: Version) {
    let far = LocationFilter::AbsoluteStart(at(9, 0));
    for (largest, filter) in [
        (None, LocationFilter::None),
        (Some(at(0, 1)), far),
        (Some(at(0, 1)), LocationFilter::NextObject),
        (Some(at(0, 1)), LocationFilter::RelativeStart(0)),
    ] {
        let mut pair = Pair::connected(version, Options::default());
        let mut publisher = Publisher::new(largest);
        let subscribe = subscribe_with_fill(filter);
        pair.control(Client, Local(0), subscribe).unwrap();
        while pair.step(&mut Choices::default()) {
            publisher.serve(&mut pair);
        }
        assert_eq!(pair.received(Client, Local(0)), Received::default());
        if version == Draft22 {
            let begin = TrackItem::BeginFill {
                data_stream_id: A,
                update: None,
            };
            let result = pair.write(Server, Peer(0), begin);
            assert!(is_api_error(&result.unwrap_err()), "{filter:?}");
        }
        publisher.finish(&mut pair);
        pair.run(&mut Choices::default());
        let received = pair.received(Client, Local(0));
        assert_eq!(received, Received::default().done(Done::TRACK_ENDED));
        pair.assert_clean();
    }
}

/// PUBLISH_DONE is the last thing, also if it was faster than the fill.
#[rstest]
fn a_fill_that_outlives_the_subscription(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.split = 3;
        let mut publisher = Publisher::new(Some(at(1, 1)));
        let subscribe = subscribe_with_fill(LocationFilter::None);
        pair.control(Client, Local(0), subscribe).unwrap();
        pair.run(&mut Choices::default());
        publisher.serve(&mut pair);
        publisher.finish(&mut pair);
        pair.run(choices);
        let received = pair.received(Client, Local(0));
        let fill = "fill: 0.0/0 0.1/0 0.2/0 1.0/0 1.1/0 end";
        let expected = Received::new(&[fill], &[]).done(Done::TRACK_ENDED);
        assert_eq!(received, expected);
        pair.assert_clean();
    });
}

/// The track has ended already, so PUBLISH_DONE goes out right behind the answer. At draft 18,
/// the FETCH may come after both, and then it finds no subscription to join.
#[rstest]
fn a_fill_of_a_track_that_has_ended(
    #[values(Draft18, Draft22)] version: Version,
    #[values(
        (LocationFilter::None, at(0, 0)),
        (LocationFilter::AbsoluteStart(at(1, 1)), at(1, 1)),
        (LocationFilter::RelativeStart(2), at(0, 0)),
        (LocationFilter::AbsoluteStart(at(5, 0)), at(5, 0)),
    )]
    fill: (LocationFilter, AbsoluteLocation),
) {
    let (filter, first) = fill;
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        let mut publisher = Publisher::new(Some(at(1, 2)));
        pair.control(Client, Local(0), subscribe_with_fill(filter))
            .unwrap();
        loop {
            let goes_on = pair.step(choices);
            publisher.serve(&mut pair);
            publisher.finish(&mut pair);
            if !goes_on {
                break;
            }
        }
        pair.run(choices);
        let received = locations(&pair.end(Client).data);
        assert_eq!(received, objects(first, at(1, 2)));
        let done = pair.received(Client, Local(0)).done;
        assert_eq!(done, Some(Done::TRACK_ENDED));
        pair.assert_clean();
    });
}

/// Nothing but the order of the two requests has to be wrong: the peer has never heard of the
/// subscription when it refuses the FETCH, and refuses the subscription later, or not.
#[rstest]
fn a_joining_fetch_is_refused_before_the_answer(#[values(true, false)] is_accepted: bool) {
    let mut solo = Solo::connected(Draft18, Client);
    solo.give_credit();
    let subscribe = subscribe_with_fill(LocationFilter::None);
    solo.control(Local(0), subscribe).unwrap();
    let streams = |solo: &Solo| -> Vec<StreamId> {
        let is_created = |action: &TransportAction| match action {
            TransportAction::CreateBidiStream { stream_id, .. } => Some(*stream_id),
            _ => None,
        };
        solo.actions.iter().filter_map(is_created).collect()
    };
    let refuse = |solo: &mut Solo, stream_id, code| {
        let error = RequestError::new(code, "");
        solo.data(
            stream_id,
            &encoded(Draft18, Frame::RequestError(error)),
            true,
        );
    };
    let first = streams(&solo);
    assert_eq!(first.len(), 2);
    let unknown = RequestErrorCode::INVALID_JOINING_REQUEST_ID;
    refuse(&mut solo, first[1], unknown);
    assert_eq!(streams(&solo).len(), 2, "nobody knows the range yet");
    if !is_accepted {
        refuse(&mut solo, first[0], RequestErrorCode::DOES_NOT_EXIST);
        assert_eq!(streams(&solo).len(), 2);
        solo.assert_open();
        return;
    }
    let subscribe_ok = SubscribeOk::default().with_largest(at(3, 4));
    let ok = Frame::SubscribeOk {
        track_alias: 1,
        subscribe_ok,
    };
    solo.data(first[0], &encoded(Draft18, ok), false);
    let second = streams(&solo);
    assert_eq!(second.len(), 3);
    let frames = solo.sent_frames(second[2], StreamContext::None);
    let range = LocationFilter::AbsoluteRange {
        start: at(0, 0),
        end: at(3, 4),
    };
    assert!(
        matches!(&frames[..], [Frame::Fetch { request_id: 4, fetch }]
            if fetch.params.filter == Some(range)),
        "{frames:?}"
    );
    // It is not asked for a third time.
    refuse(&mut solo, second[2], unknown);
    assert_eq!(streams(&solo).len(), 3);
    solo.assert_open();
}

/// The publisher cannot fill. The subscription goes on, and the application learns of it.
#[rstest]
fn a_fill_that_fails(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] has_objects: bool,
) {
    for_random_orders(200, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        let now = pair.now;
        let subscribe = subscribe_with_fill(LocationFilter::None);
        pair.control(Client, Local(0), subscribe).unwrap();
        pair.run(choices);
        let ok = SubscribeOk::default().with_largest(at(1, 1));
        pair.control(Server, Peer(0), Message::SubscribeOk(ok))
            .unwrap();
        pair.run(choices);
        let reset = TrackItem::Reset {
            data_stream_id: A,
            code: ResetStreamErrorCode::INTERNAL_ERROR,
        };
        let (id, begin) = match version {
            Draft18 => (Peer(1), TrackItem::BeginFetch { data_stream_id: A }),
            Draft22 => (
                Peer(0),
                TrackItem::BeginFill {
                    data_stream_id: A,
                    update: None,
                },
            ),
        };
        if version == Draft18 {
            let answer = if has_objects {
                Message::FetchOk(FetchOk::new(at(1, 1), false))
            } else {
                refused(RequestErrorCode::INTERNAL_ERROR)
            };
            pair.control(Server, id, answer).unwrap();
        }
        if version == Draft22 || has_objects {
            pair.write(Server, id, begin).unwrap();
            if has_objects {
                pair.write(Server, id, object(A, 0, 0, 0, now)).unwrap();
                pair.run(choices);
            }
            pair.write(Server, id, reset).unwrap();
        }
        pair.run(choices);
        let streams = pair.received(Client, Local(0)).streams;
        match (has_objects, version) {
            (true, _) => assert_eq!(streams, ["fill: 0.0/0 reset 0"]),
            (false, Draft18) => assert_eq!(streams, ["fill: reset 0"]),
            // A reset throws away the header with the name, so nobody knows whose it was.
            (false, Draft22) => assert!(streams.is_empty(), "{streams:?}"),
        }
        pair.write(Server, Peer(0), datagram(1, 2, "x", now))
            .unwrap();
        pair.run(choices);
        pair.write(Server, Peer(0), track_ended()).unwrap();
        pair.run(choices);
        pair.wait(Duration::from_secs(60)); // For the stream that nobody knows.
        pair.run(choices);
        let received = pair.received(Client, Local(0));
        assert_eq!(received.datagrams, ["1/2 x"]);
        assert_eq!(received.done, Some(Done::TRACK_ENDED));
        pair.assert_clean();
    });
}

/// Cancelling the subscription ends its fills.
#[rstest]
fn a_subscription_with_a_fill_is_cancelled(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Client, Server)] who: Role,
) {
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        pair.split = 1 + choices.next(9);
        let mut publisher = Publisher::new(Some(at(1, 1)));
        let subscribe = subscribe_with_fill(LocationFilter::None);
        pair.control(Client, Local(0), subscribe).unwrap();
        for _ in 0..choices.next(30) {
            pair.step(choices);
            if !matches!(who, Server) {
                publisher.serve(&mut pair);
            }
        }
        if who == Server {
            pair.run(choices);
            publisher.serve(&mut pair);
        }
        let id = if who == Client { Local(0) } else { Peer(0) };
        pair.cancel(who, id).unwrap();
        // What has not been answered yet still is, by an application that works.
        while pair.step(choices) {
            let open = pair.end(Server).open();
            for (id, kind) in open {
                if kind == Kind::ServedFetch && who == Client {
                    let _ = pair.cancel(Server, id);
                }
            }
        }
        assert_eq!(pair.end(Client).open(), []);
        for (id, _) in pair.end(Server).open() {
            pair.cancel(Server, id).unwrap();
        }
        pair.run(choices);
        pair.wait(Duration::from_secs(60));
        pair.run(choices);
        pair.assert_clean();
    });
}

/// SUBSCRIBE is refused, and with it the fill.
#[rstest]
fn a_refused_subscription_with_a_fill(#[values(Draft18, Draft22)] version: Version) {
    for_random_orders(200, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        let subscribe = subscribe_with_fill(LocationFilter::None);
        pair.control(Client, Local(0), subscribe).unwrap();
        let mut is_refused = false;
        while pair.step(choices) || !is_refused {
            if !is_refused && !pair.end(Server).open().is_empty() {
                is_refused = true;
                let code = RequestErrorCode::DOES_NOT_EXIST;
                pair.control(Server, Peer(0), refused(code)).unwrap();
            }
        }
        let events = pair.take_events(Client);
        let code = rejected_with(&events, Local(0));
        assert_eq!(code, RequestErrorCode::DOES_NOT_EXIST);
        // The FETCH names a subscription that is not there, so nobody sees it.
        assert_eq!(pair.end(Server).open(), []);
        pair.assert_clean();
    });
}

// ---------------------------------------------------------------------------
// Draft 22 only: in a REQUEST_UPDATE, and more than one

fn update_with_fill(existing: RequestId, filter: LocationFilter) -> Message {
    let mut params = RequestUpdateParameters::default();
    let fill = FillParameters::default().with_filter(filter);
    params.fill = Some(fill);
    Message::RequestUpdate(RequestUpdate::new(existing, params))
}

/// Of the same group, the past goes before the present, but not if its groups come in another
/// order (5.1.2).
#[rstest]
#[case(GroupOrder::OldestFirst, [(5, false), (5, true), (6, true)])]
#[case(GroupOrder::NewestFirst, [(5, true), (6, true), (5, false)])]
fn a_fill_and_its_subscription_have_an_order(
    #[case] order: GroupOrder,
    #[case] expected: [(u64, bool); 3],
) {
    let options = Options {
        uni_credit: [1, 1], // For the control streams.
        ..Options::default()
    };
    let mut pair = Pair::connected(Draft22, options);
    let mut subscribe = subscribe_with_fill(LocationFilter::AbsoluteStart(at(5, 0)));
    if let Message::Subscribe(subscribe) = &mut subscribe {
        subscribe.params.group_order = Some(GroupOrder::OldestFirst);
        subscribe.params.fill.as_mut().unwrap().group_order = Some(order);
    }
    pair.control(Client, Local(0), subscribe).unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_largest(at(5, 1));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    let next_group = DataStreamId::new(3);
    pair.write(Server, Peer(0), begin(next_group, 6)).unwrap();
    pair.write(Server, Peer(0), begin(A, 5)).unwrap();
    let fill = TrackItem::BeginFill {
        data_stream_id: B,
        update: None,
    };
    pair.write(Server, Peer(0), fill).unwrap();
    let now = pair.now;
    pair.write(Server, Peer(0), object(B, 5, 0, 0, now))
        .unwrap();
    for _ in 0..3 {
        pair.give_credit(Server, 1);
    }
    let mut opened = Vec::new();
    for priority in pair.priorities(Server) {
        if let SendPriority::Data { rank, .. } = priority {
            // `u64::MAX - group` if the newest one goes first.
            let group = rank.group.min(u64::MAX - rank.group);
            opened.push((group, rank.from_subscription));
        }
    }
    assert_eq!(opened, expected);
}

/// Several at a time, and each says which update it is for.
#[test]
fn fills_in_updates() {
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(Draft22, Options::default());
        let mut publisher = Publisher::new(Some(at(1, 1)));
        let subscribe = subscribe_with_fill(LocationFilter::RelativeStart(1));
        pair.control(Client, Local(0), subscribe).unwrap();
        while pair.end(Client).events.is_empty() {
            pair.step(choices);
            publisher.serve(&mut pair);
        }
        let first = LocationFilter::AbsoluteRange {
            start: at(0, 0),
            end: at(0, 1),
        };
        let update = update_with_fill(Local(0), first);
        pair.control(Client, Local(1), update).unwrap();
        while pair.step(choices) {
            publisher.serve(&mut pair);
        }
        let update = update_with_fill(Local(0), LocationFilter::AbsoluteStart(at(1, 0)));
        pair.control(Client, Local(2), update).unwrap();
        while pair.step(choices) {
            publisher.serve(&mut pair);
        }
        publisher.finish(&mut pair);
        pair.run(choices);
        let expected = Received::new(
            &[
                "fill of Local(1): 0.0/0 0.1/0 end",
                "fill of Local(2): 1.0/0 1.1/0 end",
                "fill: 1.0/0 1.1/0 end",
            ],
            &[],
        );
        let received = pair.received(Client, Local(0));
        assert_eq!(received, expected.done(Done::TRACK_ENDED));
        pair.assert_clean();
    });
}

/// 3.4.1: a paused subscription has no fill.
#[test]
fn a_paused_subscription_has_no_fill() {
    let mut pair = Pair::connected(Draft22, Options::default());
    let Message::Subscribe(mut subscribe) = subscribe_with_fill(LocationFilter::None) else {
        unreachable!();
    };
    subscribe.params.forward = Some(false);
    pair.control(Client, Local(0), Message::Subscribe(subscribe))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_largest(at(1, 1));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    let begin = TrackItem::BeginFill {
        data_stream_id: A,
        update: None,
    };
    let result = pair.write(Server, Peer(0), begin);
    assert!(is_api_error(&result.unwrap_err()));
    pair.run(&mut Choices::default());
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Client, Local(0));
    assert_eq!(received, Received::default().done(Done::TRACK_ENDED));
    pair.assert_clean();
}

/// Objects of a fill lie in its range, and it has one stream.
#[test]
fn mistakes_in_a_fill() {
    let mut pair = Pair::connected(Draft22, Options::default());
    let now = pair.now;
    let filter = LocationFilter::AbsoluteStart(at(0, 1));
    pair.control(Client, Local(0), subscribe_with_fill(filter))
        .unwrap();
    pair.run(&mut Choices::default());
    let begin = |data_stream_id, update| TrackItem::BeginFill {
        data_stream_id,
        update,
    };
    let result = pair.write(Server, Peer(0), begin(A, None));
    assert!(is_api_error(&result.unwrap_err()), "not accepted yet");
    let ok = SubscribeOk::default().with_largest(at(1, 1));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    let result = pair.write(Server, Peer(0), begin(A, Some(Peer(5))));
    assert!(is_api_error(&result.unwrap_err()), "another update");
    pair.write(Server, Peer(0), begin(A, None)).unwrap();
    let result = pair.write(Server, Peer(0), begin(A, None));
    assert_eq!(result, Err(Error::IdInUse));
    let result = pair.write(Server, Peer(0), begin(B, None));
    assert!(is_api_error(&result.unwrap_err()), "a second one");
    for (group, id) in [(0, 0), (1, 2)] {
        let result = pair.write(Server, Peer(0), object(A, group, id, 0, now));
        assert!(is_api_error(&result.unwrap_err()), "{group} {id}");
    }
    pair.write(Server, Peer(0), object(A, 0, 1, 0, now))
        .unwrap();
    let end = TrackItem::EndOfFetch { data_stream_id: A };
    pair.write(Server, Peer(0), end).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Client, Local(0));
    assert_eq!(received.streams, ["fill: 0.1/0 end"]);
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// Draft 18 only: the joining FETCH of a peer that is not ours (10.12.2)

fn joining_fetch(request_id: u64, joining_request_id: u64, start: JoiningStart) -> Bytes {
    let frame = Frame::JoiningFetch {
        request_id,
        joining_request_id,
        start,
        params: FetchParameters::default(),
    };
    encoded(Draft18, frame)
}

fn subscribe_ok_at(largest: AbsoluteLocation) -> Message {
    let ok = SubscribeOk::default().with_largest(largest);
    Message::SubscribeOk(ok)
}

/// The filter of the FETCH that the application got as `Peer(id)`.
fn fetch_filter(solo: &Solo, id: u64) -> Option<LocationFilter> {
    solo.end.events.iter().find_map(|event| match event {
        Event::Control {
            request_id,
            message: Message::Fetch(fetch),
        } if *request_id == Peer(id) => fetch.params.filter,
        _ => None,
    })
}

const SUBSCRIBE: StreamId = StreamId::Peer(1);
const FETCH: StreamId = StreamId::Peer(2);

/// The streams of the two have no order, and the FETCH waits for the answer to the SUBSCRIBE.
#[rstest]
fn a_joining_fetch(
    #[values(true, false)] fetch_first: bool,
    #[values(true, false)] fin: bool,
    #[values(
        (JoiningStart::Relative(1), at(1, 0)),
        (JoiningStart::Relative(9), at(0, 0)),
        (JoiningStart::Absolute(0), at(0, 0)),
        (JoiningStart::Absolute(2), at(2, 0)),
    )]
    start: (JoiningStart, AbsoluteLocation),
) {
    let mut solo = Solo::connected(Draft18, Server);
    solo.give_credit();
    let fetch = joining_fetch(2, 0, start.0);
    let subscribe = raw_subscribe(Draft18, 0);
    if fetch_first {
        solo.bidi(FETCH, &fetch, fin);
        solo.bidi(SUBSCRIBE, &subscribe, false);
    } else {
        solo.bidi(SUBSCRIBE, &subscribe, false);
        solo.bidi(FETCH, &fetch, fin);
    }
    assert_eq!(solo.end.open().len(), 1, "it waits");
    solo.control(Peer(0), subscribe_ok_at(at(2, 1))).unwrap();
    let range = LocationFilter::AbsoluteRange {
        start: start.1,
        end: at(2, 1),
    };
    assert_eq!(fetch_filter(&solo, 1), Some(range));
    let ok = Message::FetchOk(FetchOk::new(at(2, 1), false));
    solo.control(Peer(1), ok).unwrap();
    solo.assert_open();
    assert!(solo.end.session.leftovers().len() < 5);
}

/// The reasons for which one is refused.
#[test]
fn joining_fetches_that_are_refused() {
    let start = JoiningStart::Absolute(0);
    let refused_with = |solo: &Solo| solo.refused_with(FETCH, FrameType::Fetch);
    // The stream of the SUBSCRIBE is there, but it is no subscription.
    let mut solo = Solo::connected(Draft18, Server);
    solo.bidi(SUBSCRIBE, &refused_request(Draft18, 0), true);
    solo.bidi(FETCH, &joining_fetch(2, 0, start), true);
    let code = RequestErrorCode::INVALID_JOINING_REQUEST_ID;
    assert_eq!(refused_with(&solo), code);
    // The SUBSCRIBE is refused while the FETCH waits.
    let mut solo = Solo::connected(Draft18, Server);
    solo.bidi(SUBSCRIBE, &raw_subscribe(Draft18, 0), false);
    solo.bidi(FETCH, &joining_fetch(2, 0, start), true);
    let refusal = refused(RequestErrorCode::UNAUTHORIZED);
    solo.control(Peer(0), refusal).unwrap();
    assert_eq!(refused_with(&solo), code);
    // Nothing has been published, or nothing in this range.
    for largest in [None, Some(at(3, 0))] {
        let mut solo = Solo::connected(Draft18, Server);
        solo.bidi(SUBSCRIBE, &raw_subscribe(Draft18, 0), false);
        let start = JoiningStart::Absolute(4);
        solo.bidi(FETCH, &joining_fetch(2, 0, start), true);
        let ok = SubscribeOk {
            largest,
            ..SubscribeOk::default()
        };
        solo.control(Peer(0), Message::SubscribeOk(ok)).unwrap();
        assert_eq!(refused_with(&solo), RequestErrorCode::INVALID_RANGE);
    }
    // 10.12.2: the subscription is paused.
    let mut solo = Solo::connected(Draft18, Server);
    let subscribe = SubscribeRequest::new(track("b"))
        .with_params(SubscribeParameters::default().with_forward(false));
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe,
    };
    solo.bidi(SUBSCRIBE, &encoded(Draft18, frame), false);
    solo.control(Peer(0), subscribe_ok_at(at(2, 1))).unwrap();
    solo.bidi(FETCH, &joining_fetch(2, 0, start), true);
    assert_eq!(refused_with(&solo), RequestErrorCode::INVALID_RANGE);
    solo.assert_open();
}

/// 10.12.2: updates that came before it count for it.
#[test]
fn a_joining_fetch_behind_an_update() {
    let mut solo = Solo::connected(Draft18, Server);
    let subscribe = SubscribeRequest::new(track("b"))
        .with_params(SubscribeParameters::default().with_forward(false));
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe,
    };
    solo.bidi(SUBSCRIBE, &encoded(Draft18, frame), false);
    solo.control(Peer(0), subscribe_ok_at(at(2, 1))).unwrap();
    let params = RequestUpdateParameters::default().with_forward(true);
    let update = Frame::RequestUpdate {
        request_id: 2,
        params,
    };
    let update = encoded_on(Draft18, FrameType::Subscribe, true, update);
    solo.data(SUBSCRIBE, &update, false);
    solo.bidi(FETCH, &joining_fetch(4, 0, JoiningStart::Relative(0)), true);
    assert_eq!(fetch_filter(&solo, 2), None, "it waits for the update");
    let ok = RequestUpdateOk::default().with_largest(at(5, 3));
    solo.control(Peer(1), Message::RequestUpdateOk(ok)).unwrap();
    let range = LocationFilter::AbsoluteRange {
        start: at(5, 0),
        end: at(5, 3),
    };
    assert_eq!(fetch_filter(&solo, 2), Some(range));
    solo.assert_open();
}

/// Waiting has a limit, in time and in number.
#[test]
fn joining_fetches_that_wait_too_long() {
    let mut solo = Solo::connected(Draft18, Server);
    let limit = MAX_JOINING_FETCHES as u64;
    for id in 1..=limit + 1 {
        let fetch = joining_fetch(2 * id, 0, JoiningStart::Absolute(0));
        solo.bidi(StreamId::Peer(id), &fetch, false);
    }
    let refused_with = |solo: &Solo, id| solo.refused_with(StreamId::Peer(id), FrameType::Fetch);
    let code = refused_with(&solo, limit + 1);
    assert_eq!(code, RequestErrorCode::EXCESSIVE_LOAD);
    solo.wait(Duration::from_secs(1));
    assert_eq!(solo.written(StreamId::Peer(1)), (Bytes::new(), false));
    solo.wait(Duration::from_secs(1));
    for id in 1..=limit {
        assert_eq!(refused_with(&solo, id), RequestErrorCode::TIMEOUT);
    }
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// The peer gives up a FETCH that waits.
#[test]
fn a_joining_fetch_that_is_cancelled() {
    let mut solo = Solo::connected(Draft18, Server);
    solo.bidi(
        FETCH,
        &joining_fetch(2, 0, JoiningStart::Absolute(0)),
        false,
    );
    solo.input(TransportInput::ResetStream {
        stream_id: FETCH,
        code: CANCELLED,
    });
    solo.bidi(SUBSCRIBE, &raw_subscribe(Draft18, 0), false);
    solo.control(Peer(0), subscribe_ok_at(at(2, 1))).unwrap();
    assert_eq!(fetch_filter(&solo, 1), None);
    assert_eq!(solo.end.open().len(), 1);
    solo.assert_open();
}

/// What goes out at draft 18: SUBSCRIBE first, and FETCH joins it.
#[test]
fn a_fill_at_draft_18_is_a_joining_fetch() {
    let mut solo = Solo::connected(Draft18, Client);
    solo.give_credit();
    let subscribe = subscribe_with_fill(LocationFilter::RelativeStart(3));
    solo.control(Local(0), subscribe).unwrap();
    let is_created = |action: &TransportAction| match action {
        TransportAction::CreateBidiStream { stream_id, .. } => Some(*stream_id),
        _ => None,
    };
    let streams: Vec<_> = solo.actions.iter().filter_map(is_created).collect();
    assert_eq!(streams.len(), 2);
    let frames = solo.sent_frames(streams[0], StreamContext::None);
    assert!(
        matches!(&frames[..], [Frame::Subscribe { request_id: 0, subscribe }]
            if subscribe.params.fill.is_none()),
        "{frames:?}"
    );
    let frames = solo.sent_frames(streams[1], StreamContext::None);
    assert!(
        matches!(
            frames[..],
            [Frame::JoiningFetch {
                request_id: 2,
                joining_request_id: 0,
                start: JoiningStart::Relative(2),
                ..
            }]
        ),
        "{frames:?}"
    );
    solo.assert_open();
}
