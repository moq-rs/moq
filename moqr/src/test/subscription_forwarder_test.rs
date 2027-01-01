//! The forwarder, with subscribers that read when a test wants it. Many scenarios are those of
//! moxygen's `MoQSubscriptionForwarderTest`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::{
    AbsoluteLocation, BeginSubgroupOptions, DataStreamId, Error, FlowControlState, FullTrackName,
    LocationFilter, ObjectHeader, PropertyValue, PublishDone, PublishDoneStatusCode, PublishOk,
    RequestErrorCode, RequestId, RequestUpdateParameters, ResetStreamErrorCode, SubgroupIdFormat,
    SubscribeRequest, TrackConsumer, TrackItem, TrackNamespace, encode_properties, property,
};
use rstest::rstest;

use crate::{
    ForwarderBacklog, ForwarderEvent, ForwarderSettings, MoQSubscriptionForwarder, SubscriberId,
};

const SOURCE: RequestId = RequestId::Local(0);
const A: DataStreamId = DataStreamId::new(100);
const B: DataStreamId = DataStreamId::new(200);

fn header(group: u64, id: u64) -> ObjectHeader {
    header_in(0, group, id)
}

fn header_in(subgroup: u64, group: u64, id: u64) -> ObjectHeader {
    let mut header = ObjectHeader::new(group, id);
    header.subgroup = Some(subgroup);
    header
}

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn name() -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["n"]), "t")
}

fn subscribe(filter: LocationFilter) -> SubscribeRequest {
    let mut request = SubscribeRequest::new(name());
    request.params.filter = Some(filter);
    request
}

fn forward(forward: bool) -> RequestUpdateParameters {
    let mut params = RequestUpdateParameters::default();
    params.forward = Some(forward);
    params
}

/// A forwarder, and what each subscriber has got: a text for each stream, in the order in
/// which they have begun.
struct Test {
    forwarder: MoQSubscriptionForwarder,
    now: Instant,
    received: BTreeMap<(SubscriberId, DataStreamId), String>,
    datagrams: BTreeMap<SubscriberId, Vec<String>>,
    begins: Vec<TrackItem>,
    /// Of all streams of the source.
    subgroup: u64,
}

impl Test {
    fn new() -> Self {
        Self::with(MoQSubscriptionForwarder::new(name()))
    }

    fn with(forwarder: MoQSubscriptionForwarder) -> Self {
        Self {
            forwarder,
            now: Instant::now(),
            received: BTreeMap::new(),
            datagrams: BTreeMap::new(),
            begins: Vec::new(),
            subgroup: 0,
        }
    }

    fn subscriber(&mut self) -> SubscriberId {
        self.subscriber_with(LocationFilter::NextObject)
    }

    fn subscriber_with(&mut self, filter: LocationFilter) -> SubscriberId {
        self.forwarder.add_subscriber(&subscribe(filter)).unwrap().0
    }

    fn give(&mut self, item: TrackItem) {
        self.try_give(item).unwrap();
    }

    fn try_give(&mut self, item: TrackItem) -> Result<(), Error> {
        self.forwarder.at(self.now).consume(SOURCE, item)
    }

    fn begin(&mut self, stream: DataStreamId, group: u64) {
        self.begin_with(stream, group, SubgroupIdFormat::Zero);
    }

    fn begin_with(&mut self, stream: DataStreamId, group: u64, subgroup: SubgroupIdFormat) {
        let mut options = BeginSubgroupOptions::default();
        options.begins_with_first_object = true;
        self.give(TrackItem::BeginSubgroup {
            data_stream_id: stream,
            group,
            subgroup,
            priority: None,
            options,
        });
    }

    fn object(&mut self, stream: DataStreamId, group: u64, id: u64, payload: &str) {
        let payload = Bytes::copy_from_slice(payload.as_bytes());
        let mut forwarder = self.forwarder.at(self.now);
        forwarder
            .object(
                SOURCE,
                stream,
                header_in(self.subgroup, group, id),
                payload,
                self.now,
            )
            .unwrap();
    }

    fn end(&mut self, stream: DataStreamId) {
        self.give(TrackItem::EndOfSubgroup {
            data_stream_id: stream,
        });
    }

    fn reset(&mut self, stream: DataStreamId, code: ResetStreamErrorCode) {
        self.give(TrackItem::Reset {
            data_stream_id: stream,
            code,
        });
    }

    fn done(&mut self) {
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        self.give(TrackItem::PublishDone(done));
    }

    fn update(&mut self, id: SubscriberId, params: &RequestUpdateParameters) {
        self.forwarder.request_update(id, params).unwrap();
    }

    fn unblock(&mut self, id: SubscriberId, stream: DataStreamId) {
        self.forwarder
            .flow_control(id, stream, FlowControlState::Unblocked);
    }

    /// Reads one item, and says whether there was one.
    fn step(&mut self, id: SubscriberId) -> bool {
        let Some(item) = self.forwarder.poll_read(id) else {
            return false;
        };
        let stream = item.data_stream_id();
        let text = stream.map(|stream| self.received.entry((id, stream)).or_default());
        match (&item, text) {
            (TrackItem::BeginSubgroup { group, .. }, Some(text)) => {
                assert!(text.is_empty(), "a stream begins twice");
                *text = format!("group {group}:");
                self.begins.push(item);
            }
            (TrackItem::BeginObject { header, .. }, Some(text)) => {
                *text += &format!(" {}", header.id);
            }
            (TrackItem::ObjectPayload { payload, .. }, Some(text)) => {
                *text += &format!(" {}", String::from_utf8_lossy(payload));
            }
            (TrackItem::EndOfSubgroup { .. }, Some(text)) => *text += " end",
            (TrackItem::Reset { code, .. }, Some(text)) => *text += &format!(" reset {}", code.0),
            (TrackItem::Datagram { header, .. }, None) => {
                let text = format!("{}.{}", header.group, header.id);
                self.datagrams.entry(id).or_default().push(text);
            }
            (TrackItem::PublishDone(_), None) => {
                self.datagrams
                    .entry(id)
                    .or_default()
                    .push("done".to_owned());
            }
            (item, _) => panic!("{item:?}"),
        }
        true
    }

    /// Everything, and there is always room.
    fn read(&mut self, id: SubscriberId) {
        loop {
            let streams = self.received.keys().filter(|(of, _)| *of == id);
            for (_, stream) in streams.copied().collect::<Vec<_>>() {
                self.unblock(id, stream);
            }
            if !self.step(id) {
                return;
            }
        }
    }

    fn streams(&self, id: SubscriberId) -> Vec<&str> {
        let received = self.received.iter().filter(|((of, _), _)| *of == id);
        received.map(|(_, text)| text.as_str()).collect()
    }

    fn others(&self, id: SubscriberId) -> Vec<&str> {
        let others = self.datagrams.get(&id).into_iter().flatten();
        others.map(String::as_str).collect()
    }

    fn events(&mut self) -> Vec<ForwarderEvent> {
        std::iter::from_fn(|| self.forwarder.poll_event()).collect()
    }
}

#[test]
fn every_subscriber_gets_every_object() {
    let mut test = Test::new();
    let subscribers = [test.subscriber(), test.subscriber()];
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.read(subscribers[0]);
    // Two streams at the same time.
    test.begin(B, 1);
    test.object(B, 1, 0, "x");
    test.object(A, 0, 1, "");
    test.object(A, 0, 2, "c");
    test.end(A);
    test.end(B);
    test.done();
    for id in subscribers {
        test.read(id);
        assert_eq!(
            test.streams(id),
            ["group 0: 0 a 1 2 c end", "group 1: 0 x end"]
        );
        assert_eq!(test.others(id), ["done"]);
    }
    assert!(test.forwarder.is_empty());
    assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
}

#[test]
fn an_item_is_there_once_until_the_last_one_has_read_it() {
    let mut test = Test::new();
    let (fast, slow) = (test.subscriber(), test.subscriber());
    let payload = "x".repeat(1000);
    test.begin(A, 0);
    for id in 0..10 {
        test.object(A, 0, id, &payload);
        test.read(fast);
    }
    let all = test.forwarder.backlog().subgroup_bytes;
    assert!((10_000..12_000).contains(&all), "{all}");
    // The header of the stream, and one object of two items.
    assert!(test.step(slow));
    let stream = *test.received.keys().last().unwrap();
    test.unblock(slow, stream.1);
    assert!(test.step(slow) && test.step(slow));
    let rest = test.forwarder.backlog().subgroup_bytes;
    assert_eq!(rest, all / 10 * 9);
    test.forwarder.remove_subscriber(slow);
    assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
    // The other one goes on.
    test.object(A, 0, 10, "z");
    test.read(fast);
    assert!(test.streams(fast)[0].ends_with("10 z"));
}

#[test]
fn a_blocked_stream_does_not_hold_up_the_others() {
    let mut test = Test::new();
    let id = test.subscriber();
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.begin(B, 1);
    test.object(B, 1, 0, "b");
    while test.step(id) {}
    assert_eq!(test.streams(id), ["group 0:", "group 1:"]);
    let streams: Vec<_> = test.received.keys().map(|(_, stream)| *stream).collect();
    test.unblock(id, streams[1]);
    while test.step(id) {}
    assert_eq!(test.streams(id), ["group 0:", "group 1: 0 b"]);
    let blocked = FlowControlState::Blocked;
    test.forwarder.flow_control(id, streams[1], blocked);
    test.object(B, 1, 1, "c");
    assert!(!test.step(id));

    // Who has a task for each stream asks for just this one.
    let item = test.forwarder.poll_stream(id, streams[0]);
    assert!(
        matches!(item, Some(TrackItem::BeginObject { data_stream_id, .. })
        if data_stream_id == streams[0])
    );
    assert!(test.forwarder.poll_stream(id, streams[0]).is_some());
    assert_eq!(test.forwarder.poll_stream(id, streams[0]), None);
}

#[rstest]
#[case(SubgroupIdFormat::Zero, SubgroupIdFormat::Zero)]
#[case(SubgroupIdFormat::FirstObject, SubgroupIdFormat::Present(3))]
#[case(SubgroupIdFormat::Present(8), SubgroupIdFormat::Present(8))]
fn who_comes_late_begins_with_the_next_object(
    #[case] format: SubgroupIdFormat,
    #[case] expected: SubgroupIdFormat,
) {
    let mut test = Test::new();
    let early = test.subscriber();
    test.subgroup = match format {
        SubgroupIdFormat::Zero => 0,
        SubgroupIdFormat::Present(id) => id,
        _ => 3,
    };
    test.begin_with(A, 5, format);
    test.object(A, 5, 3, "c");
    // In the middle of an object.
    let header = header_in(test.subgroup, 5, 4);
    let (data_stream_id, at) = (A, test.now);
    test.give(TrackItem::BeginObject {
        data_stream_id,
        header,
        length: 2,
        at,
    });
    let late = test.subscriber();
    let payload = Bytes::from_static(b"dd");
    test.give(TrackItem::ObjectPayload {
        data_stream_id,
        payload,
    });
    test.object(A, 5, 5, "e");
    test.end(A);
    test.read(early);
    test.read(late);
    assert_eq!(test.streams(early), ["group 5: 3 c 4 dd 5 e end"]);
    assert_eq!(test.streams(late), ["group 5: 5 e end"]);
    let begins = test.begins.iter().map(|item| match item {
        TrackItem::BeginSubgroup {
            subgroup, options, ..
        } => (*subgroup, options.begins_with_first_object),
        item => panic!("{item:?}"),
    });
    assert_eq!(
        begins.collect::<Vec<_>>(),
        [(format, true), (expected, false)]
    );
}

#[test]
fn the_filter_says_where_a_subscription_begins_and_ends() {
    let mut test = Test::new();
    let end_group = 1;
    let start = AbsoluteLocation::new(0, 1);
    let groups = test.subscriber_with(LocationFilter::AbsoluteStartGroupEnd { start, end_group });
    let end = AbsoluteLocation::new(1, 0);
    let range = test.subscriber_with(LocationFilter::AbsoluteRange { start, end });
    for (stream, group) in [(A, 0), (B, 1), (A, 2)] {
        test.begin(stream, group);
        test.object(stream, group, 0, "a");
        test.object(stream, group, 1, "b");
        test.end(stream);
    }
    test.read(groups);
    test.read(range);
    assert_eq!(
        test.streams(groups),
        ["group 0: 1 b end", "group 1: 0 a 1 b end"]
    );
    // The rest of the last subgroup exists, so this is no normal end (11.3.2). Nothing of it has
    // been read when it was given up, so it does not even begin.
    assert_eq!(test.streams(range), ["group 0: 1 b end"]);
    // Nobody is sent away: the filter can still move.
    assert!(!test.forwarder.is_empty());
}

#[test]
fn a_stream_that_leaves_the_filter_is_reset() {
    let mut test = Test::new();
    let id = test.subscriber();
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.read(id);
    let mut params = RequestUpdateParameters::default();
    params.filter = Some(LocationFilter::AbsoluteStart(AbsoluteLocation::new(0, 3)));
    test.update(id, &params);
    test.object(A, 0, 1, "b");
    test.object(A, 0, 2, "c");
    test.object(A, 0, 3, "d");
    test.end(A);
    test.read(id);
    assert_eq!(
        test.streams(id),
        ["group 0: 0 a reset 1", "group 0: 3 d end"]
    );

    params.filter = Some(LocationFilter::AbsoluteRange {
        start: AbsoluteLocation::new(5, 1),
        end: AbsoluteLocation::new(5, 0),
    });
    let error = test.forwarder.request_update(id, &params).unwrap_err();
    assert_eq!(error.error_code, RequestErrorCode::INVALID_RANGE);
    let request = subscribe(params.filter.unwrap());
    let error = test.forwarder.add_subscriber(&request).unwrap_err();
    assert_eq!(error.error_code, RequestErrorCode::INVALID_RANGE);
}

#[test]
fn a_paused_subscriber_gets_nothing_and_no_gaps() {
    let mut test = Test::new();
    let (id, other) = (test.subscriber(), test.subscriber());
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.read(id);
    test.update(id, &forward(false));
    test.object(A, 0, 1, "b");
    test.update(id, &forward(true));
    test.object(A, 0, 2, "c");
    test.end(A);
    test.read(id);
    test.read(other);
    assert_eq!(
        test.streams(id),
        ["group 0: 0 a reset 1", "group 0: 2 c end"]
    );
    assert_eq!(test.streams(other), ["group 0: 0 a 1 b 2 c end"]);
}

#[test]
fn a_subgroup_that_was_declined_stays_away_until_asked_for() {
    let mut test = Test::new();
    let (id, other) = (test.subscriber(), test.subscriber());
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.read(id);
    let (_, stream) = *test.received.keys().next().unwrap();
    test.forwarder.delivery_cancelled(id, stream);
    test.object(A, 0, 1, "b");
    // Other subgroups are not concerned.
    test.begin(B, 1);
    test.object(B, 1, 0, "x");
    test.read(id);
    assert_eq!(test.streams(id), ["group 0: 0 a", "group 1: 0 x"]);
    test.update(id, &forward(true));
    test.object(A, 0, 2, "c");
    test.read(id);
    let expected = ["group 0: 0 a", "group 1: 0 x", "group 0: 2 c"];
    assert_eq!(test.streams(id), expected);
    test.read(other);
    assert_eq!(
        test.streams(other),
        ["group 0: 0 a 1 b 2 c", "group 1: 0 x"]
    );
}

#[test]
fn a_reset_of_the_source_reaches_those_who_know_the_stream() {
    let mut test = Test::new();
    let (reader, sleeper) = (test.subscriber(), test.subscriber());
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.read(reader);
    test.object(A, 0, 1, "b");
    test.reset(A, ResetStreamErrorCode::DELIVERY_TIMEOUT);
    test.read(reader);
    test.read(sleeper);
    assert_eq!(test.streams(reader), ["group 0: 0 a reset 2"]);
    assert!(test.streams(sleeper).is_empty());
    assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
    // The same stream ID may come again.
    test.begin(A, 1);
}

/// The oldest subgroup goes, and only for those who wait for it.
#[test]
fn who_is_too_far_behind_loses_the_oldest_subgroup() {
    let settings = ForwarderSettings {
        max_bytes: 5_000,
        ..ForwarderSettings::default()
    };
    let forwarder = MoQSubscriptionForwarder::new(name()).with_settings(settings);
    let mut test = Test::with(forwarder);
    let (fast, slow, stuck) = (test.subscriber(), test.subscriber(), test.subscriber());
    let payload = "x".repeat(1_000);
    for group in 0..20 {
        test.begin(A, group);
        test.object(A, group, 0, &payload);
        if group == 0 {
            // It knows the stream, and then does not go on.
            assert!(test.step(stuck));
        }
        test.end(A);
        test.read(fast);
        assert!(test.forwarder.backlog().subgroup_bytes <= 5_000);
    }
    test.read(slow);
    test.read(stuck);
    assert_eq!(test.streams(fast).len(), 20);
    assert!(test.streams(fast).iter().all(|text| text.ends_with("end")));
    let slow_ones: Vec<_> = (16..20)
        .map(|n| format!("group {n}: 0 {payload} end"))
        .collect();
    assert_eq!(test.streams(slow), slow_ones);
    let stuck_ones = test.streams(stuck);
    assert_eq!(stuck_ones[0], "group 0: reset 5");
    assert_eq!(stuck_ones[1..], slow_ones);
    assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
}

fn with_timeout(property: u64, timeout: Duration) -> Test {
    let ms = u64::try_from(timeout.as_millis()).unwrap();
    let properties = [(property, moqp::PropertyValue::Integer(ms))];
    let extensions = encode_properties(properties).unwrap();
    Test::with(MoQSubscriptionForwarder::with_track(
        name(),
        None,
        extensions,
    ))
}

/// Nothing of it has been sent, so nobody misses anything if it is not begun at all.
#[test]
fn a_subgroup_that_is_stale_is_skipped() {
    let mut test = with_timeout(property::OBJECT_DELIVERY_TIMEOUT, ms(100));
    let (id, header_only, reader) = (test.subscriber(), test.subscriber(), test.subscriber());
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    let deadline = test.now + ms(100);
    assert_eq!(test.forwarder.poll_timeout(), Some(deadline));
    assert!(test.step(header_only));
    test.read(reader);
    test.now += ms(60);
    test.begin(B, 1);
    test.object(B, 1, 0, "b");
    test.now += ms(39);
    test.forwarder.handle_timeout(test.now);
    assert_eq!(test.forwarder.poll_timeout(), Some(deadline));
    test.now += ms(1);
    test.forwarder.handle_timeout(test.now);
    // Later objects of the subgroup do not bring it back.
    test.object(A, 0, 1, "c");
    for id in [id, header_only, reader] {
        test.read(id);
    }
    assert_eq!(test.streams(id), ["group 1: 0 b"]);
    assert_eq!(
        test.streams(header_only),
        ["group 0: reset 2", "group 1: 0 b"]
    );
    // What has begun is for the session to judge.
    assert_eq!(test.streams(reader), ["group 0: 0 a 1 c", "group 1: 0 b"]);
    assert_eq!(test.forwarder.poll_timeout(), None);
}

#[test]
fn a_subgroup_counts_as_old_from_its_end_on() {
    let mut test = with_timeout(property::SUBGROUP_DELIVERY_TIMEOUT, ms(100));
    let id = test.subscriber();
    let mut request = subscribe(LocationFilter::NextObject);
    request.params.subgroup_delivery_timeout = Some(ms(30));
    let hurried = test.forwarder.add_subscriber(&request).unwrap().0;
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.now += ms(500);
    assert_eq!(test.forwarder.poll_timeout(), None);
    test.end(A);
    // The smaller one of both counts.
    assert_eq!(test.forwarder.poll_timeout(), Some(test.now + ms(30)));
    test.forwarder.handle_timeout(test.now + ms(30));
    assert_eq!(test.forwarder.poll_timeout(), Some(test.now + ms(100)));
    test.read(hurried);
    assert!(test.streams(hurried).is_empty());
    // An update counts at once.
    let mut params = RequestUpdateParameters::default();
    params.subgroup_delivery_timeout = Some(ms(20));
    test.update(id, &params);
    assert_eq!(test.forwarder.poll_timeout(), Some(test.now + ms(20)));
    test.read(id);
    assert_eq!(test.streams(id), ["group 0: 0 a end"]);
}

#[test]
fn the_first_object_can_change_the_timeouts() {
    let mut test = with_timeout(property::OBJECT_DELIVERY_TIMEOUT, ms(100));
    test.subscriber();
    test.begin(A, 0);
    let mut header = header(0, 0);
    let none = [(
        property::OBJECT_DELIVERY_TIMEOUT,
        moqp::PropertyValue::Integer(0),
    )];
    header.extensions = encode_properties(none).unwrap();
    let mut forwarder = test.forwarder.at(test.now);
    forwarder
        .object(SOURCE, A, header, Bytes::new(), test.now)
        .unwrap();
    assert_eq!(test.forwarder.poll_timeout(), None);
}

#[test]
fn datagrams_wait_only_for_a_while() {
    let settings = ForwarderSettings {
        max_datagrams: 3,
        ..ForwarderSettings::default()
    };
    let forwarder = MoQSubscriptionForwarder::new(name()).with_settings(settings);
    let mut test = Test::with(forwarder);
    let id = test.subscriber();
    let start = AbsoluteLocation::new(0, 4);
    let filtered = test.subscriber_with(LocationFilter::AbsoluteStart(start));
    for object in 0..5 {
        test.give(TrackItem::Datagram {
            header: header(0, object),
            payload: Bytes::from_static(b"d"),
            last_in_group: false,
            at: test.now,
        });
    }
    test.done();
    test.read(id);
    test.read(filtered);
    assert_eq!(test.others(id), ["0.2", "0.3", "0.4", "done"]);
    assert_eq!(test.others(filtered), ["0.4", "done"]);
}

#[test]
fn the_end_comes_after_all_that_waits() {
    let mut test = Test::new();
    let id = test.subscriber();
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.end(A);
    test.begin(B, 1);
    test.object(B, 1, 0, "b");
    test.done();
    let error = test
        .forwarder
        .add_subscriber(&subscribe(LocationFilter::None));
    assert_eq!(
        error.unwrap_err().error_code,
        RequestErrorCode::DOES_NOT_EXIST
    );
    assert!(
        test.try_give(TrackItem::EndOfSubgroup { data_stream_id: B })
            .is_err()
    );
    assert!(test.step(id));
    assert!(!test.step(id), "it still has a stream");
    test.read(id);
    // The second one was not complete.
    assert_eq!(test.streams(id), ["group 0: 0 a end"]);
    assert_eq!(test.others(id), ["done"]);
    assert_eq!(test.events(), [ForwarderEvent::Empty]);
}

#[test]
fn the_source_learns_whether_anybody_wants_it() {
    let mut test = Test::new();
    assert_eq!(test.events(), []);
    let one = test.subscriber();
    let two = test.forwarder.add_publish_subscriber(false).unwrap();
    assert_eq!(test.events(), [ForwarderEvent::ForwardChanged(true)]);
    test.update(one, &forward(false));
    assert_eq!(test.events(), [ForwarderEvent::ForwardChanged(false)]);
    // Draft 18 says it in PUBLISH_OK.
    let mut ok = PublishOk::default();
    ok.params.forward = Some(true);
    test.forwarder.publish_ok(two, &ok).unwrap();
    assert_eq!(test.events(), [ForwarderEvent::ForwardChanged(true)]);
    // Nothing has changed for whoever asks only now.
    test.update(two, &forward(false));
    test.update(two, &forward(true));
    assert_eq!(test.events(), []);
    test.forwarder.remove_subscriber(two);
    test.forwarder.remove_subscriber(one);
    let expected = [ForwarderEvent::ForwardChanged(false), ForwarderEvent::Empty];
    assert_eq!(test.events(), expected);
}

#[test]
fn the_answers_tell_what_the_track_is_like() {
    let extensions = with_timeout(property::OBJECT_DELIVERY_TIMEOUT, ms(5));
    let extensions = extensions.forwarder.extensions().clone();
    let largest = AbsoluteLocation::new(3, 3);
    let forwarder = MoQSubscriptionForwarder::with_track(name(), Some(largest), extensions.clone());
    let mut test = Test::with(forwarder);
    let (_, ok) = { test.forwarder }
        .add_subscriber(&subscribe(LocationFilter::None))
        .unwrap();
    assert_eq!((ok.largest, &ok.extensions), (Some(largest), &extensions));

    test = Test::with(MoQSubscriptionForwarder::with_track(
        name(),
        Some(largest),
        extensions,
    ));
    let id = test.subscriber();
    test.begin(A, 4);
    test.object(A, 4, 7, "");
    let largest = Some(AbsoluteLocation::new(4, 7));
    // Older objects do not change it.
    test.begin(B, 2);
    test.object(B, 2, 9, "");
    let request = test.forwarder.publish_request();
    assert_eq!(
        (request.largest, &request.full_track_name),
        (largest, &name())
    );
    let ok = test.forwarder.request_update(id, &forward(true)).unwrap();
    assert_eq!(ok.largest, largest);
    test.read(id);
    assert_eq!(
        test.streams(id),
        ["group 4: 7"],
        "it begins with the next object"
    );
}

#[test]
fn a_source_that_breaks_the_order_gets_errors() {
    let mut test = Test::new();
    let (data_stream_id, at) = (A, test.now);
    let begin_object = |id, length| TrackItem::BeginObject {
        data_stream_id,
        header: header(0, id),
        length,
        at,
    };
    let payload = |payload: &'static str| TrackItem::ObjectPayload {
        data_stream_id,
        payload: payload.into(),
    };
    let end = TrackItem::EndOfSubgroup { data_stream_id };
    assert_eq!(test.try_give(begin_object(0, 1)), Err(Error::UnknownId));
    test.begin(A, 0);
    assert!(test.try_give(payload("a")).is_err());
    test.give(begin_object(0, 2));
    assert!(test.try_give(begin_object(1, 0)).is_err());
    assert!(test.try_give(payload("abc")).is_err());
    assert!(test.try_give(end.clone()).is_err());
    test.give(payload("ab"));
    // The same object, another group, another subgroup, and another priority.
    let mut other_priority = header(0, 1);
    other_priority.priority = Some(3);
    let wrong = [
        header(0, 0),
        header(1, 1),
        header_in(1, 0, 1),
        other_priority,
    ];
    for header in wrong {
        let mut forwarder = test.forwarder.at(at);
        let result = forwarder.object(SOURCE, A, header, Bytes::new(), at);
        assert!(result.is_err());
    }
    test.give(end.clone());
    assert_eq!(test.try_give(end), Err(Error::UnknownId));
    assert!(
        test.try_give(TrackItem::BeginFetch { data_stream_id })
            .is_err()
    );
}

const C: DataStreamId = DataStreamId::new(300);

/// The second publisher begins its groups again. Everybody goes on where the first one was.
#[test]
fn another_source_can_take_over() {
    let mut test = Test::new();
    let (early, slow) = (test.subscriber(), test.subscriber());
    test.begin(A, 0);
    test.object(A, 0, 0, "a");
    test.object(A, 0, 1, "b");
    test.read(early);
    // Half of an object.
    let half = |stream, id| TrackItem::BeginObject {
        data_stream_id: stream,
        header: header(0, id),
        length: 2,
        at: Instant::now(),
    };
    let payload = |stream, text: &'static str| TrackItem::ObjectPayload {
        data_stream_id: stream,
        payload: Bytes::from_static(text.as_bytes()),
    };
    test.give(half(A, 2));
    test.give(payload(A, "c"));
    test.read(early);
    test.forwarder.change_source();
    assert!(test.try_give(payload(A, "c")).is_err());
    let late = test.subscriber();

    test.begin(C, 0);
    for (id, text) in [(0, "a"), (1, "b")] {
        test.object(C, 0, id, text);
    }
    test.give(half(C, 2));
    test.give(payload(C, "cc"));
    test.object(C, 0, 3, "d");
    test.end(C);
    test.begin(B, 1);
    test.object(B, 1, 0, "e");
    test.end(B);
    for id in [early, slow, late] {
        test.read(id);
    }
    let rest = ["group 0: 2 cc 3 d end", "group 1: 0 e end"];
    assert_eq!(test.streams(early)[1..], rest);
    assert_eq!(test.streams(early)[0], "group 0: 0 a 1 b 2 c reset 1");
    // It has read nothing of the stream that is gone.
    assert_eq!(test.streams(slow), rest);
    // Object 2 is the Largest one that it knows of.
    assert_eq!(test.streams(late), ["group 0: 3 d end", "group 1: 0 e end"]);
    let TrackItem::BeginSubgroup { options, .. } = &test.begins[1] else {
        panic!("{:?}", test.begins);
    };
    assert!(!options.begins_with_first_object);
    assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
}

/// Only the ID of the first object says which subgroup it is, and that object is left out.
#[test]
fn a_skipped_object_still_names_its_subgroup() {
    let mut test = Test::new();
    let id = test.subscriber();
    test.subgroup = 4;
    test.begin_with(A, 0, SubgroupIdFormat::FirstObject);
    let mut source = test.forwarder.at(test.now);
    source
        .skip_object(SOURCE, A, &header_in(4, 0, 4), 3)
        .unwrap();
    source
        .object_payload(SOURCE, A, Bytes::from_static(b"abc"))
        .unwrap();
    test.object(A, 0, 6, "x");
    test.end(A);
    test.read(id);
    assert_eq!(test.streams(id), ["group 0: 6 x end"]);
    let TrackItem::BeginSubgroup { subgroup, .. } = test.begins[0] else {
        panic!("{:?}", test.begins);
    };
    assert_eq!(subgroup, SubgroupIdFormat::Present(4));
}

#[test]
fn a_datagram_comes_once() {
    let mut test = Test::new();
    let id = test.subscriber();
    for object in [1, 2, 1, 2, 3] {
        test.give(TrackItem::Datagram {
            header: ObjectHeader::new(0, object),
            payload: Bytes::from_static(b"x"),
            last_in_group: false,
            at: test.now,
        });
    }
    test.read(id);
    assert_eq!(test.others(id), ["0.1", "0.2", "0.3"]);
}

/// Many subscribers ask for a new group, and the publisher hears it once (9.20.18).
#[test]
fn requests_for_a_new_group_become_one() {
    let dynamic = PropertyValue::Integer(1);
    let extensions = encode_properties([(property::DYNAMIC_GROUPS, dynamic)]).unwrap();
    let largest = Some(AbsoluteLocation::new(5, 1));
    let mut forwarder = MoQSubscriptionForwarder::with_track(name(), largest, extensions);
    assert!(!forwarder.new_group_request(5), "there is one already");
    assert!(forwarder.new_group_request(0));
    assert!(!forwarder.new_group_request(0));
    assert!(forwarder.new_group_request(6));
    assert!(!forwarder.new_group_request(6));
    assert!(!forwarder.new_group_request(0));
    assert!(forwarder.new_group_request(8));
    forwarder.update_largest(AbsoluteLocation::new(5, 9));
    assert!(!forwarder.new_group_request(7), "still the same group");
    forwarder.update_largest(AbsoluteLocation::new(6, 0));
    assert!(forwarder.new_group_request(7));
    forwarder.change_source();
    assert!(forwarder.new_group_request(7));

    let mut other = MoQSubscriptionForwarder::new(name());
    assert!(!other.new_group_request(0), "the publisher cannot do that");
}

/// Whatever happens in whatever order: each subscriber gets each stream without gaps, with one
/// end, and in the end nothing is left.
#[test]
fn random_steps_leave_nothing_behind() {
    for seed in 1..=300_u64 {
        let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |count: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % count
        };
        let settings = ForwarderSettings {
            max_bytes: 2_000,
            ..ForwarderSettings::default()
        };
        let mut test = with_timeout(property::OBJECT_DELIVERY_TIMEOUT, ms(50));
        test.forwarder = test.forwarder.with_settings(settings);
        let mut subscribers = Vec::new();
        let mut open: Vec<(DataStreamId, u64, u64)> = Vec::new();
        for step in 0..200 {
            match next(12) {
                0 => subscribers.push(test.subscriber()),
                1 | 2 => {
                    let stream = DataStreamId::new(step);
                    test.begin(stream, step);
                    open.push((stream, step, 0));
                }
                3..=6 if !open.is_empty() => {
                    let index = next(open.len() as u64) as usize;
                    let (stream, group, object) = open[index];
                    test.object(stream, group, object, &"x".repeat(next(300) as usize));
                    open[index].2 += 1;
                }
                7 if !open.is_empty() => {
                    let (stream, ..) = open.swap_remove(next(open.len() as u64) as usize);
                    if next(4) == 0 {
                        test.reset(stream, ResetStreamErrorCode::INTERNAL_ERROR);
                    } else {
                        test.end(stream);
                    }
                }
                8 | 9 if !subscribers.is_empty() => {
                    let id = subscribers[next(subscribers.len() as u64) as usize];
                    for _ in 0..next(8) {
                        test.step(id);
                        let known = test.received.keys().filter(|(of, _)| *of == id);
                        let known: Vec<_> = known.copied().collect();
                        if !known.is_empty() {
                            let (_, stream) = known[next(known.len() as u64) as usize];
                            test.unblock(id, stream);
                        }
                    }
                }
                10 if !subscribers.is_empty() => {
                    let index = next(subscribers.len() as u64) as usize;
                    let id = subscribers[index];
                    if next(3) == 0 {
                        test.forwarder.remove_subscriber(id);
                        subscribers.swap_remove(index);
                    } else {
                        test.update(id, &forward(next(2) == 0));
                    }
                }
                _ => {
                    test.now += ms(next(40));
                    test.forwarder.handle_timeout(test.now);
                }
            }
            assert!(test.forwarder.backlog().subgroup_bytes <= 2_000);
        }
        test.done();
        for id in subscribers {
            test.read(id);
            assert_eq!(test.others(id), ["done"]);
            for text in test.streams(id) {
                let ends = text.matches("end").count() + text.matches("reset").count();
                assert_eq!(ends, 1, "{text}");
                // Without gaps from the first object on.
                let words = text.split(' ').skip(2);
                let ids: Vec<u64> = words.filter_map(|word| word.parse().ok()).collect();
                let ids = &ids[..ids.len() - usize::from(text.contains("reset"))];
                assert!(ids.windows(2).all(|pair| pair[1] == pair[0] + 1), "{text}");
            }
        }
        assert_eq!(test.forwarder.backlog().subgroup_bytes, 0);
        assert_eq!(test.forwarder.poll_timeout(), None);
        assert!(test.forwarder.is_empty());
    }
}

/// Datagrams wait for each subscriber apart, so each counts as often as it is read.
#[test]
fn datagrams_are_in_the_backlog() {
    let mut test = Test::new();
    let ids = [test.subscriber(), test.subscriber()];
    let datagram = TrackItem::Datagram {
        header: header(0, 0),
        payload: Bytes::from_static(b"d"),
        last_in_group: false,
        at: test.now,
    };
    let size = datagram.buffered_size();
    test.give(datagram);
    for (index, id) in ids.into_iter().enumerate() {
        let backlog = test.forwarder.backlog();
        let left = 2 - index;
        assert_eq!(backlog.subgroup_bytes, 0);
        assert_eq!(
            (backlog.datagrams, backlog.datagram_bytes),
            (left, left * size)
        );
        test.read(id);
        assert_eq!(test.others(id), ["0.0"]);
    }
    assert_eq!(test.forwarder.backlog(), ForwarderBacklog::default());
}
