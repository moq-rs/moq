use std::time::{Duration, Instant};

use bytes::Bytes;
use rstest::rstest;
use sansio::Protocol;

use super::moq_session_test_common::*;
use super::{hex, is_api_error};
use crate::moq_framer::{Frame, FrameType, StreamContext};
use crate::moq_session::track_receive_state::{
    ITEM_BYTES, MAX_HELD_DATAGRAM_ALIASES, MAX_HELD_DATAGRAM_BYTES, MAX_HELD_DATAGRAMS,
};
use crate::*;

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use SessionCloseErrorCode as Code;
use Version::{Draft18, Draft22};

const TIMEOUT: Duration = Duration::from_secs(2);

/// Objects 0.. of Subgroup 0, each with one byte of payload: `a`, `b`, ...
fn subgroup_of(alias: u8, group: u8, count: u8) -> Vec<u8> {
    let mut data = vec![0x14, alias, group, 0, 0x80];
    for id in 0..count {
        // The ID counts from the object before.
        data.extend([0, 1, b'a' + id]);
    }
    data
}

fn raw_datagram(alias: u8, group: u8, id: u8, payload: &str) -> TransportInput {
    let mut data = vec![0, alias, group, id, 0x80];
    data.extend(payload.as_bytes());
    TransportInput::Datagram(data.into())
}

/// The session subscribes to `name`, and the peer answers with this alias.
fn subscribe_solo(
    solo: &mut Solo,
    id: u64,
    name: &str,
    filter: Option<LocationFilter>,
) -> StreamId {
    let mut request = SubscribeRequest::new(track(name));
    request.params.filter = filter;
    solo.take_actions();
    solo.control(Local(id), Message::Subscribe(request))
        .unwrap();
    created(&solo.take_actions())
}

fn accept(solo: &mut Solo, stream_id: StreamId, track_alias: u64) {
    let frame = Frame::SubscribeOk {
        track_alias,
        subscribe_ok: SubscribeOk::default(),
    };
    let data = encoded_on(solo.version, FrameType::Subscribe, false, frame);
    solo.data(stream_id, &data, false);
}

fn finish(solo: &mut Solo, stream_id: StreamId, stream_count: u64) {
    let frame = Frame::PublishDone {
        stream_count: Some(stream_count),
        publish_done: PublishDone::new(Done::TRACK_ENDED, ""),
    };
    let data = encoded_on(solo.version, FrameType::Subscribe, false, frame);
    solo.data(stream_id, &data, true);
}

fn connected(version: Version) -> Solo {
    let mut solo = Solo::connected(version, Client);
    solo.give_credit();
    solo.end.events.clear();
    solo
}

/// Groups `from..` with `count` objects each.
fn range(from: (u64, u64), to: (u64, u64)) -> Option<LocationFilter> {
    Some(LocationFilter::AbsoluteRange {
        start: AbsoluteLocation::new(from.0, from.1),
        end: AbsoluteLocation::new(to.0, to.1),
    })
}

fn received(solo: &Solo, id: u64) -> Received {
    Received::of(&solo.end.data, Local(id))
}

fn stop(id: u64) -> TransportAction {
    TransportAction::StopSending {
        stream_id: StreamId::Peer(id),
        code: CANCELLED,
    }
}

fn readable(id: u64, enabled: bool) -> TransportAction {
    TransportAction::SetReadable {
        stream_id: StreamId::Peer(id),
        enabled,
    }
}

// ---------------------------------------------------------------------------
// Data that is faster than its alias

/// 3.1.3.1.
#[rstest]
fn data_waits_for_its_alias(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    let arrived = solo.now;
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    solo.input(raw_datagram(7, 1, 0, "x"));
    solo.uni(StreamId::Peer(6), &subgroup_of(8, 0, 1), false);
    solo.input(raw_datagram(8, 1, 0, "y"));
    solo.wait(TIMEOUT - Duration::from_millis(1));
    assert_eq!((&solo.end.data[..], &solo.actions[..]), (&[][..], &[][..]));
    accept(&mut solo, stream_id, 7);
    assert_eq!(
        received(&solo, 0),
        Received::new(&["group 0: 0/1 a"], &["1/0 x"])
    );
    // Delivery timeouts count from here, not from when we knew the alias.
    for data in &solo.end.data {
        if let TrackItem::BeginObject { at, .. } | TrackItem::Datagram { at, .. } = data.item {
            assert_eq!(at, arrived);
        }
    }
    // Nobody ever says what 8 is.
    solo.wait(Duration::from_millis(1));
    assert_eq!(solo.take_actions(), [stop(6)]);
    // The other one goes on.
    solo.data(StreamId::Peer(5), &[0, 1, b'b'], true);
    let expected = Received::new(&["group 0: 0/1 a 1/1 b end"], &["1/0 x"]);
    assert_eq!(received(&solo, 0), expected);
    solo.data(StreamId::Peer(6), b"late", true);
    solo.assert_open();
}

#[rstest]
fn datagrams_without_an_alias_have_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    for id in 0..=MAX_HELD_DATAGRAMS as u8 {
        solo.input(raw_datagram(1, 0, id, "x"));
    }
    accept(&mut solo, stream_id, 1);
    // The first ones stay: they are nearest to the start of the track.
    let datagrams = received(&solo, 0).datagrams;
    assert_eq!(datagrams.len(), MAX_HELD_DATAGRAMS);
    assert!(datagrams.contains(&"0/0 x".into()));

    // One alias too many, and the oldest has to go.
    let first = subscribe_solo(&mut solo, 1, "b", None);
    let second = subscribe_solo(&mut solo, 2, "c", None);
    for alias in 0..=MAX_HELD_DATAGRAM_ALIASES as u8 {
        solo.input(raw_datagram(10 + alias, 0, 0, "x"));
    }
    accept(&mut solo, first, 10);
    accept(&mut solo, second, 11);
    assert_eq!(received(&solo, 1).datagrams.len(), 0);
    assert_eq!(received(&solo, 2).datagrams.len(), 1);

    // Large ones.
    let third = subscribe_solo(&mut solo, 3, "d", None);
    let large = "x".repeat(MAX_HELD_DATAGRAM_BYTES / 10);
    for id in 0..20 {
        solo.input(raw_datagram(40, 0, id, &large));
    }
    accept(&mut solo, third, 40);
    assert_eq!(received(&solo, 3).datagrams.len(), 9);
    solo.assert_open();
}

/// What is late for a track that has ended is not worth a wait, unless the
/// alias may have a new meaning.
#[rstest]
fn aliases_that_have_ended(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    finish(&mut solo, stream_id, 0);
    solo.take_actions();
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    assert_eq!(solo.take_actions(), [stop(5)]);
    solo.input(raw_datagram(7, 0, 0, "x"));

    let stream_id = subscribe_solo(&mut solo, 1, "b", None);
    solo.uni(StreamId::Peer(6), &subgroup_of(7, 0, 1), true);
    assert_eq!(solo.take_actions(), []);
    accept(&mut solo, stream_id, 7);
    // The datagram is gone.
    assert_eq!(
        received(&solo, 1),
        Received::new(&["group 0: 0/1 a end"], &[])
    );
    solo.assert_open();
}

/// 3.1.3.
#[rstest]
fn one_alias_for_two_tracks(#[values(Draft18, Draft22)] version: Version) {
    for by_publish in [false, true] {
        for is_ending in [false, true] {
            let mut solo = connected(version);
            let first = subscribe_solo(&mut solo, 0, "a", None);
            let second = subscribe_solo(&mut solo, 1, "c", None);
            accept(&mut solo, first, 7);
            solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
            if is_ending {
                finish(&mut solo, first, 2);
                assert_eq!(received(&solo, 0).done, None);
            }
            if by_publish {
                solo.bidi(StreamId::Peer(6), &raw_publish(version, 1, 7), false);
            } else {
                accept(&mut solo, second, 7);
            }
            if is_ending {
                // The publisher thinks that the first one is over, so it is.
                let expected = Received::new(&["group 0: 0/1 a reset 1"], &[]);
                assert_eq!(received(&solo, 0), expected.done(Done::TRACK_ENDED));
                solo.assert_open();
            } else {
                assert_eq!(solo.closed_with(), Code::DUPLICATE_TRACK_ALIAS);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Several subscriptions with one alias

/// 3.1: each object goes to all whose filters select it.
#[test]
fn a_shared_alias() {
    let mut solo = connected(Draft22);
    let filters = [range((0, 0), (0, 1)), range((0, 1), (1, 0)), None];
    let mut streams = Vec::new();
    for (id, filter) in (0..).zip(filters) {
        let name = if id == 2 { "other" } else { "a" };
        streams.push(subscribe_solo(&mut solo, id, name, filter));
    }
    accept(&mut solo, streams[0], 7);
    accept(&mut solo, streams[1], 7);
    accept(&mut solo, streams[2], 8);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 3), true);
    solo.uni(StreamId::Peer(6), &subgroup_of(7, 1, 2), true);
    solo.uni(StreamId::Peer(7), &subgroup_of(7, 2, 2), true);
    for id in 0..3 {
        solo.input(raw_datagram(7, 0, id, "x"));
    }
    let first = Received::new(&["group 0: 0/1 a 1/1 b end"], &["0/0 x", "0/1 x"]);
    let streams_of_second = ["group 0: 1/1 b 2/1 c end", "group 1: 0/1 a end"];
    let second = Received::new(&streams_of_second, &["0/1 x", "0/2 x"]);
    assert_eq!(received(&solo, 0), first);
    assert_eq!(received(&solo, 1), second);
    assert_eq!(received(&solo, 2), Received::default());

    // PUBLISH_DONE cannot say which of the streams it means, so time decides.
    finish(&mut solo, streams[0], 1);
    assert_eq!(received(&solo, 0).done, None);
    // This one is open when the time is over.
    solo.uni(StreamId::Peer(8), &subgroup_of(7, 0, 1), false);
    solo.wait(TIMEOUT);
    assert_eq!(received(&solo, 0).done, None);
    // And this one is only for the other.
    solo.uni(StreamId::Peer(9), &subgroup_of(7, 0, 2), false);
    solo.data(StreamId::Peer(8), &[], true);
    let received_by_first = received(&solo, 0);
    assert_eq!(received_by_first.done, Some(Done::TRACK_ENDED));
    assert_eq!(received_by_first.streams.len(), 2);
    assert_eq!(received(&solo, 1).streams.len(), 3);

    // The last one that wants the data is gone.
    solo.take_actions();
    let cancel = Command::Cancel {
        request_id: Local(1),
        code: Some(CANCELLED),
    };
    solo.command(cancel).unwrap();
    assert!(solo.actions.contains(&stop(9)));
    solo.assert_open();
}

/// How a subgroup looks to somebody who does not get its first object.
#[test]
fn a_subgroup_that_is_not_complete() {
    let mut solo = connected(Draft22);
    let first = subscribe_solo(&mut solo, 0, "a", range((0, 2), (0, 3)));
    let second = subscribe_solo(&mut solo, 1, "a", range((0, 0), (9, 0)));
    accept(&mut solo, first, 7);
    // It is open when the second one comes to know of it.
    // Subgroup ID = first Object ID, end of group, first object.
    solo.uni(StreamId::Peer(5), &hex("5A 07 00 80 01 01 'b"), false);
    accept(&mut solo, second, 7);
    solo.data(StreamId::Peer(5), &hex("00 01 'c 00 01 'd 00 01 'e"), true);
    let begins: Vec<_> = solo
        .end
        .data
        .iter()
        .filter_map(|data| match data.item {
            TrackItem::BeginSubgroup {
                subgroup, options, ..
            } => Some((data.request_id, subgroup, options)),
            _ => None,
        })
        .collect();
    let [one, two] = begins[..] else {
        panic!("{begins:?}");
    };
    // Alone, the first one got what the publisher said.
    assert!(one.2.contains_last_in_group);
    let options = |contains_last_in_group| BeginSubgroupOptions {
        contains_last_in_group,
        begins_with_first_object: false,
    };
    // The end of the group is behind the end of the first filter. Without its
    // first object, nobody could tell the ID of the subgroup.
    let id = SubgroupIdFormat::Present(1);
    let is_first =
        |begin: &(RequestId, SubgroupIdFormat, BeginSubgroupOptions)| begin.0 == Local(0);
    let (one, two) = if is_first(&one) {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(one.0, Local(0));
    assert_eq!(two, (Local(1), id, options(true)));
    assert_eq!(
        received(&solo, 1).streams,
        ["group 0: 2/1 c 3/1 d 4/1 e end"]
    );
    // The first one saw all that the publisher sent, until they shared.
    assert_eq!(
        received(&solo, 0).streams,
        ["group 0: 1/1 b 2/1 c 3/1 d end"]
    );
    // Now that they share, the end of the group is behind the first filter.
    solo.end.data.clear();
    solo.uni(StreamId::Peer(6), &hex("5A 07 00 80 02 01 'c"), true);
    let of_first = solo
        .end
        .data
        .iter()
        .find(|data| data.request_id == Local(0));
    let expected = TrackItem::BeginSubgroup {
        data_stream_id: solo.end.data[0].item.data_stream_id().unwrap(),
        group: 0,
        subgroup: SubgroupIdFormat::FirstObject,
        priority: Some(0x80),
        options: BeginSubgroupOptions {
            contains_last_in_group: false,
            begins_with_first_object: true,
        },
    };
    assert_eq!(of_first.unwrap().item, expected);
}

/// Somebody who joins the alias when a stream is open waits for its end too.
#[test]
fn joining_an_open_stream() {
    let mut solo = connected(Draft22);
    let first = subscribe_solo(&mut solo, 0, "a", None);
    let second = subscribe_solo(&mut solo, 1, "a", None);
    accept(&mut solo, first, 7);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    accept(&mut solo, second, 7);
    solo.data(StreamId::Peer(5), &[0, 1, b'b'], false);
    finish(&mut solo, second, 1);
    solo.wait(TIMEOUT);
    let expected = Received::new(&["group 0: 1/1 b"], &[]);
    assert_eq!(received(&solo, 1), expected);
    solo.data(StreamId::Peer(5), &[], true);
    let expected = Received::new(&["group 0: 1/1 b end"], &[]);
    assert_eq!(received(&solo, 1), expected.done(Done::TRACK_ENDED));
    solo.assert_open();
}

/// A PUBLISH that shares its alias with a subscription, and waits.
#[test]
fn a_shared_alias_with_a_publish() {
    let mut solo = connected(Draft22);
    let stream_id = subscribe_solo(&mut solo, 0, "b", None);
    accept(&mut solo, stream_id, 7);
    solo.bidi(StreamId::Peer(1), &raw_publish(Draft22, 1, 7), false);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    assert_eq!(received(&solo, 0).streams.len(), 1);
    solo.control(Peer(0), Message::PublishOk(PublishOk::default()))
        .unwrap();
    // From now on, it gets a share too.
    solo.data(StreamId::Peer(5), &[0, 1, b'b'], true);
    let of_publish = Received::of(&solo.end.data, Peer(0));
    assert_eq!(of_publish.streams, ["group 0: 1/1 b end"]);
    assert_eq!(received(&solo, 0).streams, ["group 0: 0/1 a 1/1 b end"]);
    solo.assert_open();
}

// ---------------------------------------------------------------------------
// Filters

/// Draft 18 has no filter that ends inside a group (18, 5.1.2). So the peer
/// sends all of the group, and the session takes the rest away.
#[rstest]
fn a_range_that_ends_inside_a_group(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let filter = range((1, 1), (2, 0));
    let mut request = SubscribeRequest::new(track("a"));
    request.params.filter = filter;
    solo.control(Local(0), Message::Subscribe(request)).unwrap();
    let stream_id = created(&solo.actions);
    let frames = solo.sent_frames(stream_id, StreamContext::None);
    let [Frame::Subscribe { subscribe, .. }] = &frames[..] else {
        panic!("{frames:?}");
    };
    let on_wire = match version {
        Draft18 => Some(LocationFilter::AbsoluteStartGroupEnd {
            start: AbsoluteLocation::new(1, 1),
            end_group: 2,
        }),
        Draft22 => filter,
    };
    assert_eq!(subscribe.params.filter, on_wire);
    accept(&mut solo, stream_id, 7);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 2, 3), true);
    solo.input(raw_datagram(7, 2, 0, "x"));
    solo.input(raw_datagram(7, 2, 1, "y"));
    let expected = match version {
        Draft18 => Received::new(&["group 2: 0/1 a end"], &["2/0 x"]),
        // It asked for a range that ends there. More is a mistake of the
        // publisher, and the application sees it.
        Draft22 => Received::new(&["group 2: 0/1 a 1/1 b 2/1 c end"], &["2/0 x", "2/1 y"]),
    };
    assert_eq!(received(&solo, 0), expected);
    solo.assert_open();
}

#[rstest]
fn the_publisher_keeps_to_the_filter(#[values(Draft18, Draft22)] version: Version) {
    let mut params = SubscribeParameters::default();
    params.filter = Some(LocationFilter::NextObject);
    let mut pair = Pair::connected(version, Options::default());
    let mut request = SubscribeRequest::new(track("a"));
    request.params = params;
    pair.control(Client, Local(0), Message::Subscribe(request))
        .unwrap();
    pair.run(&mut Choices::default());
    let mut ok = SubscribeOk::default();
    ok.largest = Some(AbsoluteLocation::new(4, 2));
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    let now = pair.now;
    pair.write(Server, Peer(0), begin(A, 4)).unwrap();
    let result = pair.write(Server, Peer(0), object(A, 4, 2, 0, now));
    assert!(is_api_error(&result.unwrap_err()));
    let result = pair.write(Server, Peer(0), datagram(4, 2, "x", now));
    assert!(is_api_error(&result.unwrap_err()));
    pair.write(Server, Peer(0), object(A, 4, 3, 0, now))
        .unwrap();
    pair.write(Server, Peer(0), datagram(5, 0, "x", now))
        .unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["group 4: 3/0"], &["5/0 x"]);
    assert_eq!(pair.received(Client, Local(0)), expected);
}

#[test]
fn location_filters() {
    use LocationFilter as Filter;
    let at = AbsoluteLocation::new;
    let everything = SubscribeRange::EVERYTHING;
    let from = |start| SubscribeRange {
        start,
        ..everything
    };
    let largest = Some(at(5, 3));
    for (filter, largest, range) in [
        (Filter::None, largest, everything),
        (Filter::NextObject, largest, from(at(5, 4))),
        (Filter::NextObject, None, everything),
        (Filter::NextObject, Some(at(5, u64::MAX)), from(at(6, 0))),
        (
            Filter::NextObject,
            Some(at(u64::MAX, u64::MAX)),
            from(at(u64::MAX, u64::MAX)),
        ),
        (Filter::RelativeStart(0), largest, from(at(6, 0))),
        (Filter::RelativeStart(1), largest, from(at(5, 0))),
        (Filter::RelativeStart(9), largest, everything),
        (Filter::RelativeStart(0), None, everything),
        (
            Filter::RelativeStart(0),
            Some(at(u64::MAX, 0)),
            from(at(u64::MAX, 0)),
        ),
        (Filter::AbsoluteStart(at(1, 2)), largest, from(at(1, 2))),
        (
            Filter::AbsoluteStartGroupEnd {
                start: at(1, 2),
                end_group: 3,
            },
            None,
            SubscribeRange {
                start: at(1, 2),
                end: at(3, u64::MAX),
            },
        ),
        (
            Filter::AbsoluteRange {
                start: at(1, 2),
                end: at(3, 4),
            },
            None,
            SubscribeRange {
                start: at(1, 2),
                end: at(3, 4),
            },
        ),
    ] {
        assert_eq!(to_subscribe_range(filter, largest), range, "{filter:?}");
    }
    let range = to_subscribe_range(range((1, 2), (3, 4)).unwrap(), None);
    let contains = |group, object| range.contains(at(group, object));
    assert!(contains(1, 2) && contains(2, 9) && contains(3, 4));
    assert!(!contains(1, 1) && !contains(3, 5) && !contains(0, 9));
}

// ---------------------------------------------------------------------------
// Sending

/// What goes in on one side comes out on the other, unchanged.
#[rstest]
fn every_field_gets_through(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    let mut header = ObjectHeader::new(3, 5);
    header.subgroup = Some(4);
    header.priority = Some(17);
    let gap = (0x3C, PropertyValue::Integer(2));
    header.extensions = encode_properties([gap]).unwrap();
    let mut last = ObjectHeader::new(3, 9);
    last.subgroup = Some(4);
    last.priority = Some(17);
    last.status = ObjectStatus::EndOfGroup;
    let begin_object = |header: &ObjectHeader, length| TrackItem::BeginObject {
        data_stream_id: A,
        header: header.clone(),
        length,
        at: now,
    };
    let mut in_datagram = ObjectHeader::new(4, 1);
    in_datagram.priority = Some(1);
    let items = [
        TrackItem::BeginSubgroup {
            data_stream_id: A,
            group: 3,
            subgroup: SubgroupIdFormat::Present(4),
            priority: Some(17),
            options: BeginSubgroupOptions {
                contains_last_in_group: true,
                begins_with_first_object: false,
            },
        },
        begin_object(&header, 2),
        payload(A, b"ab"),
        begin_object(&last, 0),
        end_of_subgroup(A),
        TrackItem::Datagram {
            header: in_datagram,
            payload: Bytes::from_static(b"d"),
            last_in_group: true,
            at: now,
        },
    ];
    for item in &items {
        pair.write(Server, Peer(0), item.clone()).unwrap();
    }
    pair.run(&mut Choices::default());
    let received = pair.take_data(Client);
    let id = received[0].item.data_stream_id().unwrap();
    let mut expected = items.to_vec();
    for item in &mut expected {
        match item {
            TrackItem::BeginSubgroup { data_stream_id, .. }
            | TrackItem::BeginObject { data_stream_id, .. }
            | TrackItem::ObjectPayload { data_stream_id, .. }
            | TrackItem::EndOfSubgroup { data_stream_id } => *data_stream_id = id,
            _ => {}
        }
    }
    let received: Vec<_> = received.into_iter().map(|data| data.item).collect();
    assert_eq!(received, expected);
}

/// 5.1.
#[rstest]
fn the_priority_of_a_stream(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.give_credit();
    let mut request = SubscribeRequest::new(track("a"));
    request.params.priority = Some(3);
    request.params.group_order = Some(GroupOrder::NewestFirst);
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe: request,
    };
    solo.bidi(StreamId::Peer(1), &encoded(version, frame), false);
    let mut ok = SubscribeOk::default();
    let priority = PropertyValue::Integer(4);
    ok.extensions = encode_properties([(property::DEFAULT_PUBLISHER_PRIORITY, priority)]).unwrap();
    solo.control(Peer(0), Message::SubscribeOk(ok)).unwrap();
    let mut opened = |data_stream_id, own| {
        solo.take_actions();
        let item = TrackItem::BeginSubgroup {
            data_stream_id,
            group: 9,
            subgroup: SubgroupIdFormat::Present(2),
            priority: own,
            options: BeginSubgroupOptions::default(),
        };
        solo.write(Peer(0), item).unwrap();
        match solo.actions[0] {
            TransportAction::CreateUniStream { priority, .. } => priority,
            ref action => panic!("{action:?}"),
        }
    };
    let expected = |publisher| SendPriority::Data {
        subscriber: 3,
        publisher,
        request: Peer(0),
        rank: RankInRequest {
            fill_in_other_order: false,
            group: u64::MAX - 9,
            from_subscription: true,
            subgroup: 2,
        },
    };
    assert_eq!(opened(A, None), expected(4));
    assert_eq!(opened(B, Some(5)), expected(5));
}

/// The peer does not want this subgroup, but the rest of the track.
#[rstest]
fn stop_sending_for_one_stream(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = Solo::connected(version, Server);
    solo.give_credit();
    solo.bidi(StreamId::Peer(1), &raw_subscribe(version, 0), false);
    let ok = Message::SubscribeOk(SubscribeOk::default());
    solo.control(Peer(0), ok).unwrap();
    solo.take_actions();
    solo.write(Peer(0), begin(A, 0)).unwrap();
    let TransportAction::CreateUniStream { stream_id, .. } = solo.actions[0] else {
        panic!("{:?}", solo.actions);
    };
    solo.take_actions();
    solo.end.events.clear();

    // The application writes before it has seen the event.
    let code = ResetStreamErrorCode::TOO_FAR_BEHIND;
    let input = Timed::new(solo.now, TransportInput::StopSending { stream_id, code });
    solo.end.session.handle_read(input).unwrap();
    let late = TrackData::new(Peer(0), object(A, 0, 0, 0, solo.now));
    let late = Timed::new(solo.now, late);
    assert_eq!(solo.end.session.handle_write(late), Ok(()));
    let mut actions = solo.end.poll(solo.now);
    let cancelled = Event::DeliveryCancelled {
        request_id: Peer(0),
        data_stream_id: A,
        code,
    };
    assert_eq!(solo.end.events, [cancelled]);
    // From now on it has no excuse.
    let result = solo.write(Peer(0), object(A, 0, 0, 0, solo.now));
    assert_eq!(result, Err(Error::UnknownId));
    solo.write(Peer(0), begin(B, 0)).unwrap();
    solo.write(Peer(0), end_of_subgroup(B)).unwrap();
    solo.write(Peer(0), track_ended()).unwrap();
    actions.append(&mut solo.take_actions());
    assert_eq!(actions[0], TransportAction::ResetStream { stream_id, code });
    // It was opened, so it counts.
    let context = StreamContext::Request {
        request: FrameType::Subscribe,
        update: false,
    };
    let create = |action: &TransportAction| match action {
        TransportAction::CreateUniStream { stream_id, .. } => Some(*stream_id),
        _ => None,
    };
    let stream_id = actions.iter().find_map(create).unwrap();
    solo.input(TransportInput::Finished { stream_id });
    solo.actions = actions;
    let frames = solo.sent_frames(StreamId::Peer(1), context);
    let is_two = |frame: &Frame| {
        matches!(
            frame,
            Frame::PublishDone {
                stream_count: Some(2),
                ..
            }
        )
    };
    assert!(is_two(&frames[0]), "{frames:?}");
    assert_eq!(solo.end.session.leftovers(), []);
}

#[rstest]
fn mistakes_in_track_data(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    let fails = |pair: &mut Pair, item: TrackItem| {
        let text = format!("{item:?}");
        let error = pair.write(Server, Peer(0), item).expect_err(&text);
        assert!(is_api_error(&error), "{error:?} for {text}");
    };
    pair.write(Server, Peer(0), begin(A, 1)).unwrap();
    let result = pair.write(Server, Peer(0), begin(A, 2));
    assert_eq!(result, Err(Error::IdInUse));
    for item in [payload(B, b""), end_of_subgroup(B), object(B, 1, 0, 0, now)] {
        let result = pair.write(Server, Peer(0), item);
        assert_eq!(result, Err(Error::UnknownId));
    }
    let result = pair.write(Server, Peer(9), begin(A, 1));
    assert_eq!(result, Err(Error::UnknownId));
    fails(&mut pair, payload(A, b"x"));
    fails(&mut pair, object(A, 2, 0, 0, now)); // Another group.
    pair.write(Server, Peer(0), object(A, 1, 5, 3, now))
        .unwrap();
    fails(&mut pair, payload(A, b"four"));
    pair.write(Server, Peer(0), payload(A, b"ab")).unwrap();
    fails(&mut pair, object(A, 1, 6, 0, now));
    fails(&mut pair, end_of_subgroup(A));
    pair.write(Server, Peer(0), payload(A, b"c")).unwrap();
    fails(&mut pair, object(A, 1, 5, 0, now)); // Not in order.
    let mut last = ObjectHeader::new(1, 7);
    last.subgroup = Some(0);
    last.status = ObjectStatus::EndOfTrack;
    let last = TrackItem::BeginObject {
        data_stream_id: A,
        header: last,
        length: 0,
        at: now,
    };
    pair.write(Server, Peer(0), last).unwrap();
    fails(&mut pair, object(A, 1, 8, 0, now));
    fails(&mut pair, TrackItem::BeginFetch { data_stream_id: B });
    let fill = TrackItem::BeginFill {
        data_stream_id: B,
        update: None,
    };
    fails(&mut pair, fill); // Nobody has asked.
    let end_of_fetch = TrackItem::EndOfFetch { data_stream_id: A };
    fails(&mut pair, end_of_fetch);
    // None of the mistakes has done any harm.
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["group 1: 5/3 abc 7/0 end"], &[]);
    let received = pair.received(Client, Local(0));
    assert_eq!(received, expected.done(Done::TRACK_ENDED));
    pair.assert_clean();
}

/// Without credit, data waits in the session, but not without end.
#[rstest]
fn unsent_data_has_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_stream_send = 100;
    settings.buffering_thresholds.per_session_send = 150;
    let options = Options {
        settings,
        uni_credit: [1, 1],
        ..Options::default()
    };
    let mut pair = Pair::subscribed(version, options);
    let now = pair.now;
    let too_far_behind = Err(Error::MoQPublishError(MoQPublishError::TooFarBehind));
    for stream in [A, B] {
        pair.write(Server, Peer(0), begin(stream, 0)).unwrap();
        let object = object(stream, 0, 0, 1000, now);
        pair.write(Server, Peer(0), object).unwrap();
    }
    pair.write(Server, Peer(0), payload(A, &[0; 80])).unwrap();
    let result = pair.write(Server, Peer(0), payload(A, &[0; 20]));
    assert_eq!(result, too_far_behind, "the stream");
    let result = pair.write(Server, Peer(0), payload(B, &[0; 60]));
    assert_eq!(result, too_far_behind, "the session");
    let (unsent, _) = pair.end(Server).session.buffered_bytes();
    assert!((90..150).contains(&unsent), "{unsent}");
    // The payload was refused, not lost: it may come again when there is room.
    pair.take_events(Server);
    pair.give_credit(Server, 1);
    let unblocked = Event::FlowControl {
        request_id: Peer(0),
        data_stream_id: A,
        state: FlowControlState::Unblocked,
    };
    assert_eq!(pair.take_events(Server), [unblocked]);
    pair.write(Server, Peer(0), payload(A, &[0; 920])).unwrap();
    pair.write(Server, Peer(0), payload(B, &[0; 60])).unwrap();
    // A stream that was never opened leaves no trace.
    let reset = TrackItem::Reset {
        data_stream_id: B,
        code: CANCELLED,
    };
    pair.write(Server, Peer(0), reset).unwrap();
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let received = pair.received(Client, Local(0));
    assert_eq!(
        (received.streams.len(), received.done),
        (1, Some(Done::TRACK_ENDED))
    );
    pair.assert_clean();
}

#[rstest]
fn datagrams_that_do_not_fit(#[values(Draft18, Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    for (size, length, fits) in [
        (Some(100), 50, true),
        (Some(100), 100, false),
        (None, 1, false),
    ] {
        pair.input(Server, TransportInput::MaxDatagramSize(size));
        let payload = "x".repeat(length);
        pair.write(Server, Peer(0), datagram(0, 0, &payload, now))
            .unwrap();
        pair.run(&mut Choices::default());
        assert_eq!(pair.take_data(Client).len(), usize::from(fits));
    }
}

// ---------------------------------------------------------------------------
// Receiving

/// 11.3: a stream may break off in the middle of an object.
#[rstest]
fn a_reset_in_an_object(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    let code = ResetStreamErrorCode::DELIVERY_TIMEOUT;
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    solo.data(StreamId::Peer(5), &hex("00 05 'he"), false);
    solo.input(TransportInput::ResetStream {
        stream_id: StreamId::Peer(5),
        code,
    });
    let stream = format!("group 0: 0/1 a 1/5 he reset {}", code.0);
    assert_eq!(received(&solo, 0).streams, [stream]);
    // A FIN there is a mistake, but the stream still has its end first.
    solo.uni(StreamId::Peer(6), &subgroup_of(7, 1, 0), false);
    solo.data(StreamId::Peer(6), &hex("00 05 'he"), true);
    assert_eq!(solo.closed_with(), Code::PROTOCOL_VIOLATION);
    let code = ResetStreamErrorCode::SESSION_CLOSED;
    let stream = format!("group 1: 0/5 he reset {}", code.0);
    assert_eq!(received(&solo, 0).streams[1], stream);
}

/// 5.2: when an object has arrived.
#[rstest]
fn the_arrival_of_an_object(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    let start = solo.now;
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 0), false);
    solo.data(StreamId::Peer(5), &[0, 2], false);
    solo.wait(Duration::from_millis(5));
    solo.data(StreamId::Peer(5), b"a", false);
    solo.wait(Duration::from_millis(5));
    // An empty object has no payload to wait for.
    solo.data(StreamId::Peer(5), &hex("'b 00 00 00"), false);
    let times: Vec<Instant> = solo
        .end
        .data
        .iter()
        .filter_map(|data| match data.item {
            TrackItem::BeginObject { at, .. } => Some(at),
            _ => None,
        })
        .collect();
    let first = match version {
        Draft18 => start + Duration::from_millis(5),
        Draft22 => start,
    };
    assert_eq!(times, [first, start + Duration::from_millis(10)]);
}

/// The application does not read, so we do not either.
#[rstest]
fn a_slow_application(#[values(Draft18, Draft22)] version: Version) {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_stream_receive = 1000;
    settings.buffering_thresholds.per_session_receive = 1500;
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    let setup = encoded(version, Frame::Setup(Setup::default()));
    solo.uni(CONTROL, &setup, false);
    solo.give_credit();
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    solo.take_actions();
    solo.end.reads = false;
    let mut first = subgroup_of(7, 0, 0);
    first.push(0);
    first.extend(varint(5000));
    solo.uni(StreamId::Peer(5), &first, false);
    solo.data(StreamId::Peer(5), &[b'x'; 500], false);
    assert_eq!(solo.take_actions(), []);
    solo.data(StreamId::Peer(5), &[b'x'; 500], false);
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    // Now the session is almost full. A stream that has something must wait.
    solo.uni(StreamId::Peer(6), &subgroup_of(7, 1, 3), false);
    assert_eq!(solo.take_actions(), [readable(6, false)]);
    let (_, bytes) = solo.end.session.buffered_bytes();
    assert!((1500..2000).contains(&bytes), "{bytes}");
    // For datagrams there is no room at all.
    solo.input(raw_datagram(7, 9, 0, "x"));

    // Half of it has to go before the first stream may go on.
    let mut enabled = Vec::new();
    while let Some(data) = solo.end.session.poll_read() {
        assert!(!matches!(data.message.item, TrackItem::Datagram { .. }));
        let (_, bytes) = solo.end.session.buffered_bytes();
        for action in solo.end.poll(solo.now) {
            enabled.push((action, bytes));
        }
    }
    let actions: Vec<_> = enabled.iter().map(|(action, _)| action.clone()).collect();
    assert_eq!(actions, [readable(5, true), readable(6, true)]);
    assert!(enabled[0].1 <= 750, "{enabled:?}");
    solo.input(raw_datagram(7, 9, 1, "x"));
    assert!(solo.end.session.poll_read().is_some());
    assert!(solo.end.session.poll_read().is_none());
    assert_eq!(solo.end.session.buffered_bytes(), (0, 0));

    // Cancel makes room too.
    solo.data(StreamId::Peer(5), &[b'x'; 1000], false);
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    let cancel = Command::Cancel {
        request_id: Local(0),
        code: Some(CANCELLED),
    };
    solo.command(cancel).unwrap();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// The same limit while nobody knows what the data is for.
#[rstest]
fn held_streams_have_a_limit(#[values(Draft18, Draft22)] version: Version) {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_stream_receive = 4 * ITEM_BYTES;
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    let setup = encoded(version, Frame::Setup(Setup::default()));
    solo.uni(CONTROL, &setup, false);
    solo.give_credit();
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    solo.uni(StreamId::Peer(5), &subgroup_of(7, 0, 1), false);
    assert_eq!(solo.actions, []);
    solo.data(StreamId::Peer(5), &[0, 1, b'b'], false);
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    accept(&mut solo, stream_id, 7);
    assert_eq!(solo.take_actions(), [readable(5, true)]);
    assert_eq!(received(&solo, 0).streams, ["group 0: 0/1 a 1/1 b"]);
}

/// Nobody asked for a FETCH.
#[rstest]
fn a_fetch_response_out_of_the_blue(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    solo.take_actions();
    solo.uni(StreamId::Peer(5), &hex("05 00"), false);
    assert_eq!(solo.take_actions(), [stop(5)]);
    solo.assert_open();
}

fn with_limits(version: Version, per_stream: usize, per_session: usize) -> Solo {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_stream_receive = per_stream;
    settings.buffering_thresholds.per_session_receive = per_session;
    let quic = TransportType::Quic;
    let mut solo = Solo::with(version, Client, quic, Setup::default(), settings).unwrap();
    let setup = encoded(version, Frame::Setup(Setup::default()));
    solo.uni(CONTROL, &setup, false);
    solo.give_credit();
    solo
}

/// A stream with one long object, as far as its payload.
fn long_object(alias: u8, group: u8) -> Vec<u8> {
    let mut data = subgroup_of(alias, group, 0);
    data.push(0);
    data.extend(varint(100_000));
    data
}

/// Takes one item. Returns the streams that may go on because of it.
fn read_one(solo: &mut Solo) -> Vec<TransportAction> {
    assert!(solo.end.session.poll_read().is_some());
    solo.end.poll(solo.now)
}

/// Reading starts again at half the limit, not at the end.
#[rstest]
fn a_paused_stream_goes_on_in_time(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = with_limits(version, 1000, 100_000);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    solo.end.reads = false;
    solo.take_actions();
    solo.uni(StreamId::Peer(5), &long_object(7, 0), false);
    while solo.actions.is_empty() {
        solo.data(StreamId::Peer(5), &[b'x'; 100], false);
    }
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    while read_one(&mut solo).is_empty() {}
    let (_, bytes) = solo.end.session.buffered_bytes();
    assert!((300..=500).contains(&bytes), "{bytes}");
}

/// A stream with nothing in front of the application may always go on.
#[rstest]
fn a_full_session_does_not_stop_empty_streams(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = with_limits(version, 10_000, 1000);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    accept(&mut solo, stream_id, 7);
    solo.end.reads = false;
    solo.take_actions();
    solo.uni(StreamId::Peer(5), &long_object(7, 0), false);
    solo.data(StreamId::Peer(5), &[b'x'; 1000], false);
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    let mut second = long_object(7, 1);
    second.extend([b'x'; 900]);
    solo.uni(StreamId::Peer(6), &second, false);
    assert_eq!(solo.take_actions(), [readable(6, false)]);
    // Begin, object and payload of the first stream.
    assert_eq!(read_one(&mut solo), []);
    assert_eq!(read_one(&mut solo), []);
    assert_eq!(read_one(&mut solo), [readable(5, true)]);
    let (_, bytes) = solo.end.session.buffered_bytes();
    assert!(bytes > 500, "{bytes}");
}

/// Nobody would ever tell this stream to go on.
#[test]
fn streams_that_nobody_wants_yet_go_on() {
    let mut solo = with_limits(Draft22, 10_000, 1000);
    for id in 0..2 {
        let filter = range((5 + id, 0), (5 + id, 9));
        let stream_id = subscribe_solo(&mut solo, id, "a", filter);
        accept(&mut solo, stream_id, 7);
    }
    solo.take_actions();
    let mut unknown = long_object(8, 0);
    unknown.extend([b'x'; 1000]);
    solo.uni(StreamId::Peer(5), &unknown, false);
    assert_eq!(solo.take_actions(), [readable(5, false)]);
    solo.uni(StreamId::Peer(6), &subgroup_of(7, 0, 5), false);
    assert_eq!(solo.take_actions(), []);
}

/// What a request leaves behind makes room for the others.
#[rstest]
fn cancel_lets_other_streams_go_on(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = with_limits(version, 10_000, 1000);
    for (id, name) in (0..).zip(["a", "b"]) {
        let stream_id = subscribe_solo(&mut solo, id, name, None);
        accept(&mut solo, stream_id, 7 + id);
    }
    solo.end.reads = false;
    solo.uni(StreamId::Peer(5), &long_object(7, 0), false);
    solo.data(StreamId::Peer(5), &[b'x'; 1000], false);
    solo.uni(StreamId::Peer(6), &subgroup_of(8, 0, 1), false);
    assert_eq!(solo.take_actions()[1..], [readable(6, false)]);
    let cancel = Command::Cancel {
        request_id: Local(0),
        code: Some(CANCELLED),
    };
    solo.command(cancel).unwrap();
    assert!(solo.actions.contains(&readable(6, true)));
}

/// What is left of the old track must not turn up in the new one.
#[rstest]
fn datagrams_of_the_track_before(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = connected(version);
    let stream_id = subscribe_solo(&mut solo, 0, "a", None);
    solo.input(raw_datagram(7, 0, 0, "old"));
    solo.wait(TIMEOUT);
    solo.input(raw_datagram(7, 0, 1, "new"));
    accept(&mut solo, stream_id, 7);
    assert_eq!(received(&solo, 0).datagrams, ["0/1 new"]);
    assert_eq!(solo.end.session.held_datagram_bytes(), 0);
}

/// The limit holds for headers too.
#[rstest]
fn many_streams_without_credit(#[values(Draft18, Draft22)] version: Version) {
    let mut settings = MoQSettings::default();
    settings.buffering_thresholds.per_session_send = 200;
    let options = Options {
        settings,
        uni_credit: [1, 1],
        ..Options::default()
    };
    let mut pair = Pair::subscribed(version, options);
    let now = pair.now;
    let mut failed = false;
    for id in 0..100 {
        let stream = DataStreamId::new(id);
        let result = pair.write(Server, Peer(0), begin(stream, id));
        failed |= result.is_err();
        let _ = pair.write(Server, Peer(0), object(stream, id, 0, 0, now));
        let (unsent, _) = pair.end(Server).session.buffered_bytes();
        assert!(unsent <= 200, "{unsent}");
    }
    assert!(failed);
}
