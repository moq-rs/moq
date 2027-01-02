//! Range Filters (3.3.2). Only draft 22 has them. `range_filters_test` has the rules for one object;
//! here, the two sessions apply them.

use bytes::Bytes;
use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, RequestErrorCode};
use crate::filter::{LocationFilter, RangeFilter, RangeFilterType};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{
    ControlMessage, Fetch, FetchOk, PublishOk, PublishRequest, RequestUpdate, RequestUpdateOk,
    Setup, SubscribeOk, SubscribeRequest, SubscribeTracks, SubscribeTracksOk,
};
use crate::object::{BeginSubgroupOptions, DataStreamId, SubgroupIdFormat, TrackItem};
use crate::parameter::{
    FetchParameters, FillParameters, RequestUpdateParameters, SubscribeParameters,
    SubscribeTracksParameters,
};
use crate::property::{Extensions, PropertyValue, encode_properties};
use crate::settings::MoQSettings;
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use crate::transport::{StreamId, TransportAction, TransportInput, TransportType};
use crate::{Error, Event, RequestId, Role, TrackData, Version, property};

use ControlMessage as Message;
use PublishDoneStatusCode as Done;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

/// A property that no draft has.
const LEVEL: u64 = 0x100;

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn ids(ranges: &[(u64, u64)]) -> RangeFilter {
    let ranges = ranges.iter().map(|(start, end)| *start..=*end);
    RangeFilter::object_id(0, ranges).unwrap()
}

fn level(value: u64) -> Extensions {
    encode_properties([(LEVEL, PropertyValue::Integer(value))]).unwrap()
}

fn wants_level(set_id: u8, value: u64) -> RangeFilter {
    RangeFilter::track_property(set_id, LEVEL, [value..=value]).unwrap()
}

fn namespace(name: &'static str) -> TrackNamespace {
    TrackNamespace::new([name])
}

fn subscribe_with(filters: &[RangeFilter]) -> SubscribeRequest {
    SubscribeRequest::new(track("a"))
        .with_params(SubscribeParameters::default().with_range_filters(filters.to_vec()))
}

fn subscribed(filters: &[RangeFilter]) -> Pair {
    let params = subscribe_with(filters).params;
    Pair::subscribed_with(Draft22, Options::default(), params)
}

fn update_to(filters: &[RangeFilter]) -> Message {
    let params = RequestUpdateParameters::default().with_range_filters(filters.to_vec());
    Message::RequestUpdate(RequestUpdate::new(Local(0), params))
}

fn update_ok() -> Message {
    Message::RequestUpdateOk(RequestUpdateOk::default())
}

/// `ids` of a subgroup, each with its own ID as payload.
fn write_objects(
    pair: &mut Pair,
    stream: DataStreamId,
    group: u64,
    ids: impl Iterator<Item = u64>,
) {
    let now = pair.now;
    for id in ids {
        let text = id.to_string();
        let length = text.len() as u64;
        pair.write(Server, Peer(0), object(stream, group, id, length, now))
            .unwrap();
        pair.write(Server, Peer(0), payload(stream, text.as_bytes()))
            .unwrap();
    }
}

fn write_group(pair: &mut Pair, stream: DataStreamId, group: u64, ids: impl Iterator<Item = u64>) {
    pair.write(Server, Peer(0), begin(stream, group)).unwrap();
    write_objects(pair, stream, group, ids);
    pair.write(Server, Peer(0), end_of_subgroup(stream))
        .unwrap();
}

fn with_options(item: TrackItem, format: SubgroupIdFormat, is_last: bool) -> TrackItem {
    match item {
        TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            priority,
            ..
        } => TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            subgroup: format,
            priority,
            options: BeginSubgroupOptions {
                contains_last_in_group: is_last,
                begins_with_first_object: true,
            },
        },
        item => panic!("{item:?}"),
    }
}

/// How the streams of the subscription have begun.
fn beginnings(pair: &mut Pair) -> Vec<(SubgroupIdFormat, BeginSubgroupOptions)> {
    let data = &pair.end(Client).data;
    data.iter()
        .filter_map(|data| match data.item {
            TrackItem::BeginSubgroup {
                subgroup, options, ..
            } => Some((subgroup, options)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// What may be asked for

/// Every request that may have filters.
#[derive(Debug, Clone, Copy)]
enum Place {
    Subscribe,
    Fill,
    Fetch,
    Tracks,
    Update,
    FillOfUpdate,
}

impl Place {
    fn kind(self) -> FrameType {
        match self {
            Self::Fetch => FrameType::Fetch,
            Self::Tracks => FrameType::SubscribeTracks,
            _ => FrameType::Subscribe,
        }
    }
}

/// What the peer answers to such a request. `None`: it leaves it to the application.
fn refused(place: Place, max: Option<u64>, filters: Vec<RangeFilter>) -> Option<RequestErrorCode> {
    let setup = Setup {
        max_filter_ranges: max,
        ..Setup::default()
    };
    let settings = MoQSettings::default();
    let mut solo = Solo::with(Draft22, Server, TransportType::Quic, setup, settings).unwrap();
    solo.uni(CONTROL, &self::setup(Draft22, Setup::default()), false);
    solo.give_credit();
    let fill = FillParameters::default().with_range_filters(filters.clone());
    let mut subscribe = SubscribeRequest::new(track("a"));
    let mut params = RequestUpdateParameters::default();
    let frame = match place {
        Place::Fetch => {
            let fetch = Fetch::new(track("a"))
                .with_params(FetchParameters::default().with_range_filters(filters));
            Frame::Fetch {
                request_id: 0,
                fetch,
            }
        }
        Place::Tracks => {
            let subscribe_tracks = SubscribeTracks::new(namespace("a"))
                .with_params(SubscribeTracksParameters::default().with_range_filters(filters));
            Frame::SubscribeTracks {
                request_id: 0,
                subscribe_tracks,
            }
        }
        place => {
            match place {
                Place::Subscribe => subscribe.params.range_filters = filters,
                Place::Fill => subscribe.params.fill = Some(fill),
                Place::Update => params.range_filters = filters,
                _ => params.fill = Some(fill),
            }
            Frame::Subscribe {
                request_id: 0,
                subscribe,
            }
        }
    };
    let stream_id = StreamId::Peer(1);
    solo.bidi(stream_id, &encoded(Draft22, frame), false);
    let context = |update| StreamContext::Request {
        request: place.kind(),
        update,
    };
    let mut frames = solo.sent_frames(stream_id, context(false));
    if matches!(place, Place::Update | Place::FillOfUpdate) {
        solo.control(Peer(0), subscribe_ok()).unwrap();
        solo.take_actions();
        let frame = Frame::RequestUpdate {
            request_id: 2,
            params,
        };
        let data = encoded_on(Draft22, FrameType::Subscribe, true, frame);
        solo.data(stream_id, &data, false);
        frames = solo.sent_frames(stream_id, context(true));
    }
    solo.assert_open();
    match frames.first() {
        None => None,
        Some(Frame::RequestError(error)) => Some(error.error_code),
        frame => panic!("{frame:?}"),
    }
}

#[rstest]
fn what_the_peer_may_ask_for(
    #[values(
        Place::Subscribe,
        Place::Fill,
        Place::Fetch,
        Place::Tracks,
        Place::Update,
        Place::FillOfUpdate
    )]
    place: Place,
) {
    let invalid = Some(RequestErrorCode::INVALID_FILTER);
    let subgroup = |set| RangeFilter::subgroup(set, [0..=0]).unwrap();
    let three = vec![ids(&[(0, 1), (5, 6)]), subgroup(0)];
    assert_eq!(refused(place, None, three.clone()), None);
    assert_eq!(refused(place, Some(3), three.clone()), None);
    assert_eq!(refused(place, Some(2), three), invalid);
    // Without the option, there may be none at all.
    assert_eq!(refused(place, Some(0), vec![subgroup(0)]), invalid);
    let remove = RangeFilter::remove(RangeFilterType::Subgroup);
    assert_eq!(refused(place, Some(0), vec![remove.clone()]), invalid);
    assert_eq!(refused(place, Some(1), vec![remove]), None);
    // Ones that say nothing.
    assert_eq!(
        refused(place, None, vec![subgroup(0), subgroup(0)]),
        invalid
    );
    assert_eq!(refused(place, None, vec![subgroup(0), subgroup(1)]), None);
    let odd = RangeFilter::new(RangeFilterType::ObjectProperty, super::hex("00 01 02"));
    assert_eq!(refused(place, None, vec![odd]), invalid);
    let large = RangeFilter::new(RangeFilterType::Priority, super::hex("00 81 00"));
    assert_eq!(refused(place, None, vec![large]), invalid);
}

/// The limit is for all filters of a subscription, also after an update.
#[test]
fn the_limit_counts_what_is_there() {
    let setup = Setup::default().with_max_filter_ranges(3);
    let settings = MoQSettings::default();
    let mut solo = Solo::with(Draft22, Server, TransportType::Quic, setup, settings).unwrap();
    solo.uni(CONTROL, &self::setup(Draft22, Setup::default()), false);
    solo.give_credit();
    let stream_id = StreamId::Peer(1);
    let subscribe = subscribe_with(&[ids(&[(0, 1), (5, 6)])]);
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe,
    };
    solo.bidi(stream_id, &encoded(Draft22, frame), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.take_actions();
    let mut update = |request_id, filters: Vec<RangeFilter>| {
        let params = RequestUpdateParameters::default().with_range_filters(filters);
        let frame = Frame::RequestUpdate { request_id, params };
        let data = encoded_on(Draft22, FrameType::Subscribe, true, frame);
        solo.end.events.clear();
        solo.data(stream_id, &data, false);
        // If not, the session has its answer ready, and the application hears nothing of it.
        !solo.end.events.is_empty()
    };
    let subgroups = |last: u64| {
        let ranges = (0..=last).map(|id| 2 * id..=2 * id);
        RangeFilter::subgroup(0, ranges).unwrap()
    };
    // Nobody has answered them yet, and they count.
    assert!(update(2, vec![subgroups(0)]));
    assert!(update(4, vec![ids(&[(0, 0)]), subgroups(1)]));
    assert!(update(
        6,
        vec![RangeFilter::remove(RangeFilterType::ObjectId), subgroups(2)]
    ));
    assert!(!update(8, vec![ids(&[(0, 0)])]), "that makes four");
}

/// What we would not take, we do not send either.
#[rstest]
fn what_the_application_may_ask_for(#[values(Draft18, Draft22)] version: Version) {
    let filters = [ids(&[(0, 1), (5, 6)])];
    let tracks = SubscribeTracks::new(namespace("a"))
        .with_params(SubscribeTracksParameters::default().with_range_filters(filters.to_vec()));
    let fetch = Fetch::new(track("a"))
        .with_params(FetchParameters::default().with_range_filters(filters.to_vec()));
    let mut filled = SubscribeRequest::new(track("a"));
    let fill = FillParameters::default().with_range_filters(filters.to_vec());
    filled.params.fill = Some(fill.clone());
    let requests = [
        Message::Subscribe(subscribe_with(&filters)),
        Message::Subscribe(filled),
        Message::Fetch(fetch),
        Message::SubscribeTracks(tracks),
    ];
    let with_limit = |limit| {
        let mut solo = Solo::new(version, Client);
        solo.give_credit();
        let setup = Setup::default().with_max_filter_ranges(limit);
        solo.uni(CONTROL, &self::setup(version, setup), false);
        solo
    };
    for request in requests {
        let not_supported = |result| matches!(result, Err(Error::NotSupported(_)));
        // Before its SETUP is there, we do not know what the peer takes.
        let mut early = Solo::new(version, Client);
        early.give_credit();
        assert!(not_supported(early.control(Local(0), request.clone())));
        assert!(not_supported(
            with_limit(0).control(Local(0), request.clone())
        ));
        let result = with_limit(1).control(Local(0), request.clone());
        match version {
            Draft18 => assert!(not_supported(result)),
            Draft22 => assert!(is_api_error(&result.unwrap_err())),
        }
        let result = with_limit(2).control(Local(0), request);
        assert_eq!(result.is_ok(), version == Draft22, "{result:?}");
    }
    if version == Draft18 {
        return;
    }

    // An update, on top of what is there.
    let mut pair = subscribed(&filters);
    let subgroups = |count: u64| {
        let ranges = (0..count).map(|id| 2 * id..=2 * id);
        RangeFilter::subgroup(0, ranges).unwrap()
    };
    let result = pair.control(Client, Local(1), update_to(&[subgroups(63)]));
    assert!(is_api_error(&result.unwrap_err()), "65 ranges");
    pair.control(Client, Local(1), update_to(&[subgroups(62)]))
        .unwrap();
    let result = pair.control(
        Client,
        Local(2),
        update_to(&[ids(&[(0, 0), (2, 2), (4, 4)])]),
    );
    assert!(is_api_error(&result.unwrap_err()), "65 again");
    // A fill may count as well.
    let params = RequestUpdateParameters::default().with_fill(fill);
    let update = Message::RequestUpdate(RequestUpdate::new(Local(0), params));
    let result = pair.control(Client, Local(2), update);
    assert!(is_api_error(&result.unwrap_err()));
    // Those for tracks are for SUBSCRIBE_TRACKS only.
    let subscribe = subscribe_with(&[wants_level(0, 1)]);
    let result = pair.control(Client, Local(3), Message::Subscribe(subscribe));
    assert!(is_api_error(&result.unwrap_err()));
    pair.run(&mut Choices::default());
    assert_eq!(pair.end(Server).close, None);
}

// ---------------------------------------------------------------------------
// What the publisher sends

#[test]
fn only_objects_that_pass_are_sent() {
    let mut pair = subscribed(&[ids(&[(1, 2), (5, u64::MAX)])]);
    write_group(&mut pair, A, 0, 0..7);
    // Not even a header goes out for this one.
    write_group(&mut pair, B, 1, 3..5);
    let now = pair.now;
    for id in [2, 3, 9] {
        pair.write(Server, Peer(0), datagram(2, id, "x", now))
            .unwrap();
    }
    pair.run(&mut Choices::default());
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(
        &["group 0: 1/1 1 2/1 2 5/1 5 6/1 6 end"],
        &["2/2 x", "2/9 x"],
    );
    let expected = expected.done(Done::TRACK_ENDED);
    assert_eq!(pair.received(Client, Local(0)), expected);
    // The control stream, and that one subgroup.
    assert_eq!(pair.streams_of(Server), 2);
    pair.assert_clean();
}

/// The publisher has to do it itself: the subscriber does not get the other bytes.
#[test]
fn what_does_not_pass_is_not_on_the_wire() {
    let mut solo = Solo::connected(Draft22, Server);
    solo.give_credit();
    let frame = Frame::Subscribe {
        request_id: 0,
        subscribe: subscribe_with(&[ids(&[(1, 1)])]),
    };
    solo.bidi(StreamId::Peer(1), &encoded(Draft22, frame), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.take_actions();
    let now = solo.now;
    let mut write = |item| {
        solo.write(Peer(0), item).unwrap();
        solo.take_actions()
    };
    assert_eq!(write(begin(A, 0)), []);
    assert_eq!(write(object(A, 0, 0, 3, now)), []);
    assert_eq!(write(payload(A, b"abc")), []);
    assert_eq!(write(datagram(0, 4, "x", now)), []);
    let actions = write(object(A, 0, 1, 1, now));
    assert!(matches!(
        actions[0],
        TransportAction::CreateUniStream { .. }
    ));
    // Not the first object of the subgroup, so FIRST_OBJECT is off.
    let written = |actions: &[TransportAction]| {
        let data = actions.iter().filter_map(|action| match action {
            TransportAction::WriteStreamData { data, .. } => Some(data.as_ref()),
            _ => None,
        });
        Bytes::from(data.collect::<Vec<_>>().concat())
    };
    let header = "31 00 00 01 00 01";
    assert_eq!(written(&actions), super::hex(header));
    assert_eq!(written(&write(payload(A, b"d"))), super::hex("'d"));
    assert_eq!(write(object(A, 0, 2, 3, now)), []);
}

/// The header of the stream has to be right for the objects that are left.
#[rstest]
fn how_a_filtered_subgroup_begins(
    #[values(0, 1)] first: u64,
    #[values(false, true)] is_last: bool,
) {
    use SubgroupIdFormat::{FirstObject, Present, Zero};
    for format in [Zero, FirstObject, Present(4)] {
        let subgroup = match format {
            Present(id) => id,
            Zero => 0,
            _ => 10,
        };
        let mut pair = subscribed(&[ids(&[(10 + first, 20)])]);
        let now = pair.now;
        let item = with_options(begin(A, 3), format, is_last);
        pair.write(Server, Peer(0), item).unwrap();
        for id in 10..13 {
            let mut item = object(A, 3, id, 0, now);
            if let TrackItem::BeginObject { header, .. } = &mut item {
                header.subgroup = Some(subgroup);
            }
            pair.write(Server, Peer(0), item).unwrap();
        }
        pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
        pair.run(&mut Choices::default());
        let expected = match format {
            // Whoever gets the second object only would take its ID.
            FirstObject if first > 0 => Present(10),
            format => format,
        };
        let options = BeginSubgroupOptions {
            // Some object behind the last one that passes may have been left out.
            contains_last_in_group: false,
            begins_with_first_object: first == 0,
        };
        assert_eq!(beginnings(&mut pair), [(expected, options)], "{format:?}");
        let data = pair.take_data(Client);
        let ids = data.iter().filter_map(|data| match &data.item {
            TrackItem::BeginObject { header, .. } => Some((header.id, header.subgroup)),
            _ => None,
        });
        let expected: Vec<_> = (10 + first..13).map(|id| (id, Some(subgroup))).collect();
        assert_eq!(ids.collect::<Vec<_>>(), expected);
    }
}

/// An object without a priority has that of its track.
#[test]
fn the_priority_of_the_track_counts() {
    for (default, passes) in [(None, false), (Some(5), true)] {
        let mut pair = Pair::connected(Draft22, Options::default());
        let filter = RangeFilter::priority(0, [0..=9]).unwrap();
        let subscribe = Message::Subscribe(subscribe_with(&[filter]));
        pair.control(Client, Local(0), subscribe).unwrap();
        pair.run(&mut Choices::default());
        let mut ok = SubscribeOk::default();
        if let Some(priority) = default {
            let key = property::DEFAULT_PUBLISHER_PRIORITY;
            let value = PropertyValue::Integer(priority);
            ok.extensions = encode_properties([(key, value)]).unwrap();
        }
        pair.control(Server, Peer(0), Message::SubscribeOk(ok))
            .unwrap();
        write_group(&mut pair, A, 0, 0..1);
        pair.run(&mut Choices::default());
        let received = pair.received(Client, Local(0));
        assert_eq!(!received.streams.is_empty(), passes, "{received:?}");
    }
}

/// A new stream starts blocked, and applications wait for the event.
#[test]
fn the_application_may_write_before_an_object_passes() {
    let mut options = Options {
        ..Options::default()
    };
    // One for the control stream, and nothing for data.
    options.uni_credit = [10, 1];
    let params = subscribe_with(&[ids(&[(2, 9)])]).params;
    let mut pair = Pair::subscribed_with(Draft22, options, params);
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    assert!(pair.end(Server).is_unblocked(Peer(0), A));
    write_objects(&mut pair, A, 0, 0..2);
    assert!(pair.end(Server).is_unblocked(Peer(0), A));
    // This one needs a stream, and has to wait for credit.
    write_objects(&mut pair, A, 0, 2..3);
    assert!(!pair.end(Server).is_unblocked(Peer(0), A));
    pair.give_credit(Server, 1);
    pair.run(&mut Choices::default());
    assert!(pair.end(Server).is_unblocked(Peer(0), A));
    write_objects(&mut pair, A, 0, 3..4);
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::new(&["group 0: 2/1 2 3/1 3 end"], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);
}

#[test]
fn an_object_that_does_not_pass_keeps_its_rules() {
    let mut pair = subscribed(&[ids(&[(5, 9)])]);
    let now = pair.now;
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    pair.write(Server, Peer(0), object(A, 0, 0, 3, now))
        .unwrap();
    let result = pair.write(Server, Peer(0), object(A, 0, 1, 0, now));
    assert!(
        is_api_error(&result.unwrap_err()),
        "the first is not complete"
    );
    let result = pair.write(Server, Peer(0), end_of_subgroup(A));
    assert!(is_api_error(&result.unwrap_err()));
    pair.write(Server, Peer(0), payload(A, b"ab")).unwrap();
    let result = pair.write(Server, Peer(0), payload(A, b"cd"));
    assert!(is_api_error(&result.unwrap_err()));
    pair.write(Server, Peer(0), payload(A, b"c")).unwrap();
    // The application may give it up, and nobody hears of it.
    let reset = TrackItem::Reset {
        data_stream_id: A,
        code: CANCELLED,
    };
    pair.write(Server, Peer(0), reset).unwrap();
    pair.write(Server, Peer(0), track_ended()).unwrap();
    pair.run(&mut Choices::default());
    let expected = Received::default().done(Done::TRACK_ENDED);
    assert_eq!(pair.received(Client, Local(0)), expected);
    pair.assert_clean();
}

// ---------------------------------------------------------------------------
// Updates

#[test]
fn an_update_changes_the_filters() {
    let mut pair = subscribed(&[]);
    pair.write(Server, Peer(0), begin(A, 0)).unwrap();
    write_objects(&mut pair, A, 0, 0..2);
    pair.run(&mut Choices::default());
    let change = |pair: &mut Pair, count: u64, filters: &[RangeFilter]| {
        pair.control(Client, Local(count), update_to(filters))
            .unwrap();
        pair.run(&mut Choices::default());
        pair.control(Server, Peer(count), update_ok()).unwrap();
        pair.run(&mut Choices::default());
    };
    change(&mut pair, 1, &[ids(&[(4, 4), (6, 6)])]);
    write_objects(&mut pair, A, 0, 2..5);
    // Another type: it comes on top.
    let subgroups = |id| RangeFilter::subgroup(0, [id..=id]).unwrap();
    change(&mut pair, 2, &[subgroups(1)]);
    write_objects(&mut pair, A, 0, 5..7);
    change(
        &mut pair,
        3,
        &[RangeFilter::remove(RangeFilterType::Subgroup)],
    );
    write_objects(&mut pair, A, 0, 7..8);
    change(
        &mut pair,
        4,
        &[RangeFilter::remove(RangeFilterType::ObjectId)],
    );
    write_objects(&mut pair, A, 0, 8..10);
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = "group 0: 0/1 0 1/1 1 4/1 4 8/1 8 9/1 9 end";
    let expected = Received::new(&[expected], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);
}

/// The header has said that the last object of the group will come. Without it, a FIN would tell
/// the subscriber that the group is shorter than it is.
#[rstest]
fn a_group_that_loses_its_last_object(#[values(false, true)] loses_last: bool) {
    let mut pair = subscribed(&[]);
    let item = with_options(begin(A, 0), SubgroupIdFormat::Zero, true);
    pair.write(Server, Peer(0), item).unwrap();
    write_objects(&mut pair, A, 0, 0..1);
    pair.run(&mut Choices::default());
    let last = if loses_last { 1 } else { 2 };
    pair.control(Client, Local(1), update_to(&[ids(&[(0, 0), (last, last)])]))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), update_ok()).unwrap();
    pair.run(&mut Choices::default());
    write_objects(&mut pair, A, 0, 1..3);
    pair.run(&mut Choices::default());
    pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
    pair.run(&mut Choices::default());
    let expected = match loses_last {
        true => format!("group 0: 0/1 0 1/1 1 reset {}", CANCELLED.0),
        false => "group 0: 0/1 0 2/1 2 end".into(),
    };
    assert_eq!(
        pair.received(Client, Local(0)),
        Received::new(&[&expected], &[])
    );
}

/// Objects 0 to 9 come on a stream from a publisher that does not filter.
fn unfiltered_group(alias: u8, group: u8) -> Vec<u8> {
    let mut data = vec![0x14, alias, group, 0, 0x80];
    for _ in 0..10 {
        data.extend([0, 1, b'x']);
    }
    data
}

fn ids_of(data: &[TrackData], request_id: RequestId) -> Vec<u64> {
    let data = data.iter().filter(|data| data.request_id == request_id);
    data.filter_map(|data| match &data.item {
        TrackItem::BeginObject { header, .. } | TrackItem::Datagram { header, .. } => {
            Some(header.id)
        }
        _ => None,
    })
    .collect()
}

/// The subscriber filters too: what is under way when it changes its mind, and what a publisher
/// sends that does not care.
#[test]
fn the_subscriber_takes_only_what_passes() {
    let mut solo = subscriber();
    solo.take_actions();
    let subscribe = Message::Subscribe(subscribe_with(&[ids(&[(1, 2)])]));
    solo.control(Local(0), subscribe).unwrap();
    let stream_id = created(&solo.take_actions());
    let answer = |solo: &mut Solo, update: bool, frame| {
        let data = encoded_on(Draft22, FrameType::Subscribe, update, frame);
        solo.data(stream_id, &data, false);
    };
    let ok = Frame::SubscribeOk {
        track_alias: 7,
        subscribe_ok: SubscribeOk::default(),
    };
    answer(&mut solo, false, ok);
    let mut next_stream = 1;
    let mut received = |solo: &mut Solo| {
        let group = next_stream as u8;
        solo.uni(
            StreamId::Peer(next_stream),
            &unfiltered_group(7, group),
            true,
        );
        next_stream += 1;
        let data = std::mem::take(&mut solo.end.data);
        for data in &data {
            if let TrackItem::BeginSubgroup { options, .. } = &data.item {
                assert!(!options.contains_last_in_group);
            }
        }
        ids_of(&data, Local(0))
    };
    assert_eq!(received(&mut solo), [1, 2]);
    // From now on, the publisher may use either.
    solo.control(Local(1), update_to(&[ids(&[(2, 4)])]))
        .unwrap();
    assert_eq!(received(&mut solo), [1, 2, 3, 4]);
    let subgroup = RangeFilter::subgroup(0, [1..=9]).unwrap();
    solo.control(Local(2), update_to(&[ids(&[(6, 7)]), subgroup]))
        .unwrap();
    assert_eq!(received(&mut solo), [1, 2, 3, 4], "nothing is in both");
    let remove = RangeFilter::remove(RangeFilterType::Subgroup);
    solo.control(Local(3), update_to(&[remove])).unwrap();
    assert_eq!(received(&mut solo), [1, 2, 3, 4, 6, 7]);
    let update_ok = || Frame::RequestUpdateOk(RequestUpdateOk::default());
    answer(&mut solo, true, update_ok());
    assert_eq!(received(&mut solo), [2, 3, 4, 6, 7]);
    answer(&mut solo, true, update_ok());
    answer(&mut solo, true, update_ok());
    assert_eq!(received(&mut solo), [6, 7]);

    let raw = [0, 7, 9, 6, 0x80, b'x', b'y'];
    solo.input(TransportInput::Datagram(Bytes::copy_from_slice(&raw)));
    let raw = [0, 7, 9, 5, 0x80, b'x', b'y'];
    solo.input(TransportInput::Datagram(Bytes::copy_from_slice(&raw)));
    assert_eq!(ids_of(&solo.end.data, Local(0)), [6]);
    solo.assert_open();
}

/// Its peer takes filters.
fn subscriber() -> Solo {
    let mut solo = Solo::new(Draft22, Client);
    let setup = Setup::default().with_max_filter_ranges(9);
    solo.uni(CONTROL, &self::setup(Draft22, setup), false);
    solo.give_credit();
    solo.end.events.clear();
    solo
}

/// Two subscriptions share an alias, so each of them gets the objects of both.
#[test]
fn subscriptions_with_the_same_alias() {
    let mut solo = subscriber();
    for (id, range) in [(0, (0, 3)), (1, (3, 5))] {
        solo.take_actions();
        let subscribe = Message::Subscribe(subscribe_with(&[ids(&[range])]));
        solo.control(Local(id), subscribe).unwrap();
        let stream_id = created(&solo.take_actions());
        let ok = Frame::SubscribeOk {
            track_alias: 7,
            subscribe_ok: SubscribeOk::default(),
        };
        let data = encoded_on(Draft22, FrameType::Subscribe, false, ok);
        solo.data(stream_id, &data, false);
    }
    solo.uni(StreamId::Peer(1), &unfiltered_group(7, 0), true);
    assert_eq!(ids_of(&solo.end.data, Local(0)), [0, 1, 2, 3]);
    assert_eq!(ids_of(&solo.end.data, Local(1)), [3, 4, 5]);
}

/// Whatever arrives first: the subscriber gets all objects that pass before and after the
/// update, and none that passes neither.
#[test]
fn an_update_at_any_time() {
    for_random_orders(300, |choices| {
        let mut pair = subscribed(&[ids(&[(0, 5)])]);
        pair.split = choices.next(4);
        pair.write(Server, Peer(0), begin(A, 0)).unwrap();
        let update_at = choices.next(9) as u64;
        let answer_at = choices.next(9) as u64;
        let mut is_answered = false;
        for id in 0..9 {
            if id == update_at {
                pair.control(Client, Local(1), update_to(&[ids(&[(4, 7)])]))
                    .unwrap();
            }
            for _ in 0..choices.next(4) {
                pair.step(choices);
            }
            let has_update = pair.end(Server).events.iter().any(|event| {
                let update = |message: &Message| matches!(message, Message::RequestUpdate(_));
                matches!(event, Event::Control { message, .. } if update(message))
            });
            if has_update && !is_answered && id >= answer_at {
                pair.control(Server, Peer(1), update_ok()).unwrap();
                is_answered = true;
            }
            write_objects(&mut pair, A, 0, id..id + 1);
        }
        pair.write(Server, Peer(0), end_of_subgroup(A)).unwrap();
        pair.run(choices);
        let data = pair.take_data(Client);
        let received = ids_of(&data, Local(0));
        assert!(
            received.contains(&4) && received.contains(&5),
            "{received:?}"
        );
        assert!(!received.contains(&8), "{received:?}");
        assert!(received.is_sorted());
    });
}

// ---------------------------------------------------------------------------
// FETCH and fills

fn write_fetch(pair: &mut Pair, request_id: RequestId, items: &[TrackItem]) {
    for item in items {
        pair.write(Server, request_id, item.clone()).unwrap();
    }
    pair.run(&mut Choices::default());
}

fn fetched(pair: &Pair, id: u64) -> TrackItem {
    let mut item = object(A, 0, id, 0, pair.now);
    if let TrackItem::BeginObject { header, .. } = &mut item {
        header.priority = Some(128);
    }
    item
}

/// What the filters leave out is not reported as something that does not exist.
#[test]
fn a_fetch_with_filters() {
    let mut pair = Pair::connected(Draft22, Options::default());
    let fetch = Fetch::new(track("a"))
        .with_params(FetchParameters::default().with_range_filters(vec![ids(&[(1, 1), (6, 6)])]));
    pair.control(Client, Local(0), Message::Fetch(fetch))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::FetchOk(FetchOk::new(at(0, 20), false));
    pair.control(Server, Peer(0), ok).unwrap();
    let none = |object| TrackItem::EndOfNonExistentRange {
        data_stream_id: A,
        end: at(0, object),
    };
    let unknown = |object| TrackItem::EndOfUnknownRange {
        data_stream_id: A,
        end: at(0, object),
    };
    let late = |object| TrackItem::EndOfTimedOutRange {
        data_stream_id: A,
        end: at(0, object),
    };
    let object = |id| fetched(&pair, id);
    let items = [
        TrackItem::BeginFetch { data_stream_id: A },
        object(0),
        object(1),
        none(3), // 2 and 3
        object(4),
        none(5), // only 5
        object(6),
        object(7),
        unknown(8),
        none(9), // only 9
        object(10),
        object(11),
        late(12), // only 12
        object(13),
        TrackItem::EndOfFetch { data_stream_id: A },
    ];
    write_fetch(&mut pair, Peer(0), &items);
    let expected = "fetch: 0.1/0 none to 0.3 unknown to 0.4 none to 0.5 0.6/0 unknown to 0.8 \
                    none to 0.9 unknown to 0.11 late to 0.12 end";
    assert_eq!(
        pair.received(Client, Local(0)),
        Received::new(&[expected], &[])
    );
    pair.assert_clean();
}

/// 3.4: a fill has the filters of its subscription, unless it has its own.
#[rstest]
fn a_fill_inherits_filters(#[values(false, true)] in_update: bool) {
    let subgroup = |id| RangeFilter::subgroup(0, [id..=id]).unwrap();
    let cases = [
        (vec![], "fill: 0.1/0 0.2/0 end"),
        (vec![ids(&[(2, 3)])], "fill: 0.2/0 0.3/0 end"),
        // Another type comes on top.
        (vec![subgroup(1)], "fill: end"),
        (vec![subgroup(0)], "fill: 0.1/0 0.2/0 end"),
        (
            vec![RangeFilter::remove(RangeFilterType::ObjectId)],
            "fill: 0.0/0 0.1/0 0.2/0 0.3/0 end",
        ),
    ];
    for (filters, expected) in cases {
        let fill = FillParameters::default()
            .with_range_filters(filters)
            .with_filter(LocationFilter::None);
        let mut pair = if in_update {
            // The one in the same message counts already.
            subscribed(&[ids(&[(0, 0)])])
        } else {
            let mut pair = Pair::connected(Draft22, Options::default());
            let mut subscribe = subscribe_with(&[ids(&[(1, 2)])]);
            subscribe.params.fill = Some(fill.clone());
            pair.control(Client, Local(0), Message::Subscribe(subscribe))
                .unwrap();
            pair.run(&mut Choices::default());
            let ok = SubscribeOk::default().with_largest(at(0, 3));
            pair.control(Server, Peer(0), Message::SubscribeOk(ok))
                .unwrap();
            pair
        };
        let mut update = None;
        if in_update {
            let params = RequestUpdateParameters::default()
                .with_range_filters(vec![ids(&[(1, 2)])])
                .with_fill(fill);
            let message = Message::RequestUpdate(RequestUpdate::new(Local(0), params));
            pair.control(Client, Local(1), message).unwrap();
            pair.run(&mut Choices::default());
            let ok = RequestUpdateOk::default().with_largest(at(0, 3));
            pair.control(Server, Peer(1), Message::RequestUpdateOk(ok))
                .unwrap();
            update = Some(Peer(1));
        }
        let mut items = vec![TrackItem::BeginFill {
            data_stream_id: A,
            update,
        }];
        items.extend((0..4).map(|id| fetched(&pair, id)));
        items.push(TrackItem::EndOfFetch { data_stream_id: A });
        write_fetch(&mut pair, Peer(0), &items);
        let expected = match in_update {
            true => expected.replacen("fill", "fill of Local(1)", 1),
            false => expected.into(),
        };
        let received = pair.received(Client, Local(0));
        assert_eq!(received, Received::new(&[&expected], &[]));
    }
}

// ---------------------------------------------------------------------------
// SUBSCRIBE_TRACKS

fn publish(name: &str, extensions: Extensions) -> Message {
    let publish = PublishRequest::new(track(name)).with_extensions(extensions);
    Message::Publish(publish)
}

fn subscribed_to_tracks(filters: &[RangeFilter]) -> Pair {
    let mut pair = Pair::connected(Draft22, Options::default());
    let subscribe = SubscribeTracks::new(track("a").track_namespace)
        .with_params(SubscribeTracksParameters::default().with_range_filters(filters.to_vec()));
    pair.control(Client, Local(0), Message::SubscribeTracks(subscribe))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::SubscribeTracksOk(SubscribeTracksOk::default());
    pair.control(Server, Peer(0), ok).unwrap();
    pair.run(&mut Choices::default());
    pair.take_events(Client);
    pair.take_events(Server);
    pair
}

/// Objects 0 to 9 of a PUBLISH, as the subscriber sees them.
fn published(pair: &mut Pair, ours: RequestId, peers: RequestId) -> Vec<u64> {
    let ok = Message::PublishOk(PublishOk::default());
    pair.control(Client, peers, ok).unwrap();
    pair.run(&mut Choices::default());
    let now = pair.now;
    pair.write(Server, ours, begin(A, 0)).unwrap();
    for id in 0..10 {
        pair.write(Server, ours, object(A, 0, id, 0, now)).unwrap();
    }
    pair.write(Server, ours, end_of_subgroup(A)).unwrap();
    pair.run(&mut Choices::default());
    let data = pair.take_data(Client);
    ids_of(&data, peers)
}

#[test]
fn a_track_has_to_pass_too() {
    let filters = [
        wants_level(0, 1),
        ids(&[(0, 1)]),
        wants_level(1, 2),
        RangeFilter::object_id(1, [2..=4]).unwrap(),
    ];
    let mut pair = subscribed_to_tracks(&filters);
    // The application must not even offer it.
    for extensions in [level(3), Extensions::new()] {
        let result = pair.control(Server, Local(0), publish("x", extensions));
        assert!(is_api_error(&result.unwrap_err()));
    }
    // In another namespace, it is not an answer to the request.
    let elsewhere = PublishRequest::new(FullTrackName::new(namespace("other"), "x"));
    pair.control(Server, Local(0), Message::Publish(elsewhere))
        .unwrap();
    pair.control(Server, Local(1), publish("y", level(1)))
        .unwrap();
    pair.control(Server, Local(2), publish("z", level(2)))
        .unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Client).len(), 3);
    assert_eq!(
        published(&mut pair, Local(0), Peer(0)),
        (0..10).collect::<Vec<_>>()
    );
    assert_eq!(published(&mut pair, Local(1), Peer(1)), [0, 1]);
    assert_eq!(published(&mut pair, Local(2), Peer(2)), [2, 3, 4]);

    // The filters of the subscription can change on their own.
    let params = RequestUpdateParameters::default().with_range_filters(vec![ids(&[(7, 8)])]);
    let update = Message::RequestUpdate(RequestUpdate::new(Peer(2), params));
    pair.control(Client, Local(1), update).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), update_ok()).unwrap();
    let now = pair.now;
    pair.write(Server, Local(2), begin(B, 1)).unwrap();
    for id in 0..10 {
        pair.write(Server, Local(2), object(B, 1, id, 0, now))
            .unwrap();
    }
    pair.run(&mut Choices::default());
    let data = pair.take_data(Client);
    assert_eq!(ids_of(&data, Peer(2)), [7, 8]);
}

#[test]
fn an_update_changes_the_filters_of_tracks() {
    let mut pair = subscribed_to_tracks(&[wants_level(0, 1), ids(&[(3, 3)])]);
    pair.control(Client, Local(1), update_to(&[wants_level(0, 2)]))
        .unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), update_ok()).unwrap();
    // The answer may be behind this, and then the subscriber cannot know what was applied.
    let result = pair.control(Server, Local(0), publish("x", level(1)));
    assert!(is_api_error(&result.unwrap_err()));
    pair.control(Server, Local(0), publish("x", level(2)))
        .unwrap();
    pair.run(&mut Choices::default());
    assert_eq!(published(&mut pair, Local(0), Peer(0)), [3]);
    // Those for objects cannot change here (9.5).
    let result = pair.control(Client, Local(2), update_to(&[ids(&[(1, 1)])]));
    assert!(is_api_error(&result.unwrap_err()));
}

/// 9.20.21: the publisher's session goes by the properties, and does not send them.
#[test]
fn a_subscriber_that_does_not_want_properties() {
    let priority = |value| {
        let key = property::DEFAULT_PUBLISHER_PRIORITY;
        encode_properties([
            (LEVEL, PropertyValue::Integer(1)),
            (key, PropertyValue::Integer(value)),
        ])
    };
    let low = RangeFilter::priority(0, [0..=9]).unwrap();

    let mut pair = Pair::connected(Draft22, Options::default());
    let mut subscribe = subscribe_with(std::slice::from_ref(&low));
    subscribe.params.include_properties = Some(false);
    pair.control(Client, Local(0), Message::Subscribe(subscribe))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = SubscribeOk::default().with_extensions(priority(5).unwrap());
    pair.control(Server, Peer(0), Message::SubscribeOk(ok))
        .unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    let answer = events.iter().find_map(|event| match event {
        Event::Control {
            message: Message::SubscribeOk(ok),
            ..
        } => Some(ok),
        _ => None,
    });
    assert!(answer.unwrap().extensions.is_empty());
    let now = pair.now;
    for (stream, group, own) in [(A, 0, None), (B, 1, Some(10))] {
        let mut item = begin(stream, group);
        if let TrackItem::BeginSubgroup { priority, .. } = &mut item {
            *priority = own;
        }
        pair.write(Server, Peer(0), item).unwrap();
        let mut item = object(stream, group, 0, 0, now);
        if let TrackItem::BeginObject { header, .. } = &mut item {
            header.priority = own;
        }
        pair.write(Server, Peer(0), item).unwrap();
    }
    pair.run(&mut Choices::default());
    // It has the default priority. The subscriber does not know that, and does not drop it.
    let expected = Received::new(&["group 0: 0/0"], &[]);
    assert_eq!(pair.received(Client, Local(0)), expected);

    let mut pair = Pair::connected(Draft22, Options::default());
    let subscribe = SubscribeTracks::new(track("a").track_namespace).with_params(
        SubscribeTracksParameters::default()
            .with_include_properties(false)
            .with_range_filters(vec![
                wants_level(0, 1),
                ids(&[(0, 1)]),
                wants_level(1, 2),
                RangeFilter::object_id(1, [2..=4]).unwrap(),
            ]),
    );
    pair.control(Client, Local(0), Message::SubscribeTracks(subscribe))
        .unwrap();
    pair.run(&mut Choices::default());
    let ok = Message::SubscribeTracksOk(SubscribeTracksOk::default());
    pair.control(Server, Peer(0), ok).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Local(0), publish("x", level(2)))
        .unwrap();
    pair.run(&mut Choices::default());
    let events = pair.take_events(Client);
    let Some(Event::Control {
        message: Message::Publish(publish),
        ..
    }) = events.last()
    else {
        panic!("{events:?}");
    };
    assert!(publish.extensions.is_empty());
    assert_eq!(published(&mut pair, Local(0), Peer(0)), [2, 3, 4]);
    // It cannot tell which of its filters count, and what an update does to them.
    let params = RequestUpdateParameters::default()
        .with_range_filters(vec![RangeFilter::subgroup(0, [0..=0]).unwrap()]);
    let update = Message::RequestUpdate(RequestUpdate::new(Peer(0), params));
    pair.control(Client, Local(1), update).unwrap();
    pair.run(&mut Choices::default());
    pair.control(Server, Peer(1), update_ok()).unwrap();
    pair.run(&mut Choices::default());
    pair.write(Server, Local(0), begin(B, 1)).unwrap();
    for id in 0..10 {
        pair.write(Server, Local(0), object(B, 1, id, 0, now))
            .unwrap();
    }
    pair.run(&mut Choices::default());
    let data = pair.take_data(Client);
    // The first set has only the new filter, the second one is what it was.
    assert_eq!(ids_of(&data, Peer(0)), (0..10).collect::<Vec<_>>());
}
