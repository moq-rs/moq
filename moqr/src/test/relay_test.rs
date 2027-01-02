//! The relay, with sessions at both drafts. Many scenarios are those of moxygen's `MoQRelayTest`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::Version::{Draft18, Draft22};
use moqp::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqp::filter::{LocationFilter, RangeFilter, RangeFilterType};
use moqp::message::ControlMessage as M;
use moqp::message::{
    Fetch, FetchOk, Goaway, PublishDone, PublishNamespace, PublishOk, PublishRequest, RequestError,
    RequestUpdate, RequestUpdateOk, SubscribeNamespace, SubscribeOk, SubscribeRequest,
    SubscribeTracks, TrackStatus, TrackStatusOk,
};
use moqp::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqp::parameter::{
    FetchParameters, FillParameters, GroupOrder, RequestUpdateParameters, SubscribeParameters,
    SubscribeTracksParameters,
};
use moqp::property::{Extensions, PropertyValue, encode_properties};
use moqp::settings::{BufferingThresholds, MoQSettings};
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqp::transport::FlowControlState;
use moqp::{
    Command, Error, Event, MoQPublishError, RequestId, Timed, TrackData, Version, property,
};
use rstest::rstest;
use sansio::Protocol;

use super::relay_net::{Net, waiting_bytes};
use crate::{
    CacheSettings, ForwarderSettings, MoQRelay, PublisherPolicy, RelayAction, RelayBacklog,
    RelaySettings, SessionId, SessionMessage,
};

const TRACK_ENDED: PublishDoneStatusCode = PublishDoneStatusCode::TRACK_ENDED;
const DUPLICATE: RequestErrorCode = RequestErrorCode::DUPLICATE_SUBSCRIPTION;
const S: DataStreamId = DataStreamId::new(1000);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn namespace(name: &str) -> TrackNamespace {
    TrackNamespace::new(name.split('/').map(str::to_owned))
}

fn name(track: &str) -> FullTrackName {
    let (space, track) = track.rsplit_once('/').unwrap();
    FullTrackName::new(namespace(space), track.to_owned())
}

fn subscribe(track: &str) -> SubscribeRequest {
    SubscribeRequest::new(name(track))
        .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject))
}

fn paused(track: &str) -> SubscribeRequest {
    let mut request = subscribe(track);
    request.params.forward = Some(false);
    request
}

fn fetch(track: &str, filter: LocationFilter) -> M {
    let request =
        Fetch::new(name(track)).with_params(FetchParameters::default().with_filter(filter));
    M::Fetch(request)
}

fn objects(start: AbsoluteLocation, end: AbsoluteLocation) -> LocationFilter {
    LocationFilter::AbsoluteRange { start, end }
}

fn forward(forward: bool) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_forward(forward)
}

fn new_group(group: u64) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_new_group_request(group)
}

fn subscribe_ok(largest: Option<AbsoluteLocation>) -> M {
    let mut ok = SubscribeOk::default();
    ok.largest = largest;
    M::SubscribeOk(ok)
}

fn refused(code: RequestErrorCode) -> M {
    M::RequestError(RequestError::new(code, ""))
}

fn properties(property: u64, value: u64) -> Extensions {
    encode_properties([(property, PropertyValue::Integer(value))]).unwrap()
}

impl Net {
    /// A client that publishes a namespace.
    fn publisher(&mut self, version: Version, name: &str) -> usize {
        let link = self.connect(version);
        self.publish_namespace(link, name);
        link
    }

    fn publish_namespace(&mut self, link: usize, name: &str) -> RequestId {
        let request = PublishNamespace::new(namespace(name));
        let request_id = self.request(link, M::PublishNamespace(request));
        let is_ok = |message: &M| matches!(message, M::PublishNamespaceOk(_));
        assert!(self.take(link, request_id, is_ok).is_some());
        request_id
    }

    /// One message out of those that have come. They may come in any order, because each request
    /// has a stream of its own.
    fn take(
        &mut self,
        link: usize,
        of_request: RequestId,
        is_it: impl Fn(&M) -> bool,
    ) -> Option<M> {
        let events = &mut self.links[link].events;
        let index = events.iter().position(|event| {
            matches!(event, Event::Control { request_id, message }
                if *request_id == of_request && is_it(message))
        })?;
        match events.remove(index) {
            Event::Control { message, .. } => Some(message),
            _ => None,
        }
    }

    /// A SUBSCRIBE that has its answer from the relay.
    #[track_caller]
    fn subscribed(&mut self, link: usize, request: SubscribeRequest) -> (RequestId, SubscribeOk) {
        let request_id = self.request(link, M::Subscribe(request));
        (request_id, self.subscribe_ok(link, request_id))
    }

    #[track_caller]
    fn subscribe_ok(&mut self, link: usize, request_id: RequestId) -> SubscribeOk {
        match self.message(link) {
            (id, M::SubscribeOk(ok)) if id == request_id => ok,
            other => panic!("{other:?}"),
        }
    }

    /// The SUBSCRIBE that the publisher gets from the relay.
    #[track_caller]
    fn incoming_subscribe(&mut self, link: usize) -> (RequestId, SubscribeRequest) {
        match self.message(link) {
            (id, M::Subscribe(request)) => (id, request),
            other => panic!("{other:?}"),
        }
    }

    #[track_caller]
    fn incoming_fetch(&mut self, link: usize) -> (RequestId, Fetch) {
        match self.message(link) {
            (id, M::Fetch(request)) => (id, request),
            other => panic!("{other:?}"),
        }
    }

    /// The REQUEST_UPDATE that the publisher gets. The answer is OK.
    #[track_caller]
    fn incoming_update(&mut self, link: usize) -> RequestUpdate {
        let (id, update) = match self.message(link) {
            (id, M::RequestUpdate(update)) => (id, update),
            other => panic!("{other:?}"),
        };
        self.send(link, id, M::RequestUpdateOk(RequestUpdateOk::default()));
        update
    }

    /// All of them, and those that come because of the answers.
    fn answer_updates(&mut self, link: usize) {
        loop {
            let messages = self.messages(link).into_iter();
            let updates = messages.filter(|(_, message)| matches!(message, M::RequestUpdate(_)));
            let updates: Vec<_> = updates.collect();
            if updates.is_empty() {
                return;
            }
            for (id, _) in updates {
                self.send(link, id, M::RequestUpdateOk(RequestUpdateOk::default()));
            }
        }
    }

    #[track_caller]
    fn published(&mut self, link: usize, track: &str) -> RequestId {
        self.published_as(link, PublishRequest::new(name(track)))
    }

    #[track_caller]
    fn published_as(&mut self, link: usize, request: PublishRequest) -> RequestId {
        let request_id = self.request(link, M::Publish(request));
        let is_ok = |message: &M| matches!(message, M::PublishOk(_));
        assert!(self.take(link, request_id, is_ok).is_some());
        // At draft 22, it learns with an update that nobody wants the track yet.
        if !self.is_quiet_so_far(link) {
            assert_eq!(self.incoming_update(link).params, forward(false));
        }
        request_id
    }

    fn subscribe_tracks(&mut self, link: usize, prefix: &str) -> RequestId {
        let request = SubscribeTracks::new(namespace(prefix));
        self.request(link, M::SubscribeTracks(request))
    }

    #[track_caller]
    fn incoming_publish(&mut self, link: usize) -> (RequestId, PublishRequest) {
        let messages = self.messages(link);
        let mut publishes = messages
            .into_iter()
            .filter_map(|(id, message)| match message {
                M::Publish(request) => Some((id, request)),
                _ => None,
            });
        let publish = publishes.next().expect("no PUBLISH");
        assert!(publishes.next().is_none());
        publish
    }

    fn is_quiet_so_far(&self, link: usize) -> bool {
        let mut events = self.links[link].events.iter();
        !events.any(|event| matches!(event, Event::Control { .. }))
    }

    fn is_quiet(&mut self, link: usize) -> bool {
        self.messages(link).is_empty()
    }

    /// A publisher with a subscriber, and the request at the publisher.
    fn pair(
        &mut self,
        publisher: Version,
        subscriber: Version,
    ) -> (usize, RequestId, usize, RequestId) {
        let publisher = self.publisher(publisher, "a");
        let subscriber = self.connect(subscriber);
        let subscription = self.request(subscriber, M::Subscribe(subscribe("a/t")));
        let (track, _) = self.incoming_subscribe(publisher);
        self.send(publisher, track, subscribe_ok(None));
        self.subscribe_ok(subscriber, subscription);
        (publisher, track, subscriber, subscription)
    }
}

// ---------------------------------------------------------------------------
// Subscriptions

/// One subscription for the publisher, however many subscribers there are, and at any draft.
#[rstest]
fn many_subscribers_share_a_subscription(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(Draft18, Draft22)] subscriber: Version,
) {
    let mut net = Net::new();
    let publisher = net.publisher(publisher, "a");
    let first = net.connect(subscriber);
    let one = net.request(first, M::Subscribe(subscribe("a/t")));
    let (track, request) = net.incoming_subscribe(publisher);
    assert_eq!(request.full_track_name, name("a/t"));
    // It asks before the publisher has answered.
    let second = net.connect(Draft22);
    let two = net.request(second, M::Subscribe(subscribe("a/t")));
    assert!(net.is_quiet(publisher) && net.is_quiet(first) && net.is_quiet(second));
    net.send(publisher, track, subscribe_ok(Some(at(3, 1))));
    for (link, id) in [(first, one), (second, two)] {
        assert_eq!(net.subscribe_ok(link, id).largest, Some(at(3, 1)));
    }
    net.group(publisher, track, 4, &["a", "b"]);
    let third = net.connect(Draft18);
    let (three, ok) = net.subscribed(third, subscribe("a/t"));
    assert_eq!(ok.largest, Some(at(4, 1)));
    net.group(publisher, track, 5, &["c"]);
    assert_eq!(net.received(first, one), ["4: 0=a 1=b end", "5: 0=c end"]);
    assert_eq!(net.received(second, two), ["4: 0=a 1=b end", "5: 0=c end"]);
    assert_eq!(net.received(third, three), ["5: 0=c end"]);

    net.cancel(first, one);
    net.cancel(second, two);
    assert!(!net.is_cancelled(publisher, track));
    net.cancel(third, three);
    assert!(net.is_cancelled(publisher, track));
    assert_eq!(net.relay.num_tracks(), 0);
    net.finish();
}

#[rstest]
fn the_end_of_a_track_reaches_everybody(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let (publisher, track, subscriber, subscription) = net.pair(version, version);
    net.group(publisher, track, 0, &["a"]);
    net.end(publisher, track, TRACK_ENDED);
    assert_eq!(
        net.received(subscriber, subscription),
        ["0: 0=a end", "TRACK_ENDED"]
    );
    assert_eq!(net.relay.num_tracks(), 0);
    // The next one asks again.
    net.request(subscriber, M::Subscribe(subscribe("a/t")));
    net.incoming_subscribe(publisher);
    net.finish();
}

/// Draft 22 has no code for it.
#[test]
fn a_subscription_that_has_ended_is_told_in_the_words_of_the_draft() {
    let mut net = Net::new();
    let (publisher, track, old, one) = net.pair(Draft18, Draft18);
    let new = net.connect(Draft22);
    let (two, _) = net.subscribed(new, subscribe("a/t"));
    net.end(publisher, track, PublishDoneStatusCode::SUBSCRIPTION_ENDED);
    assert_eq!(net.received(old, one), ["SUBSCRIPTION_ENDED"]);
    assert_eq!(net.received(new, two), ["TRACK_ENDED"]);
    net.finish();
}

#[rstest]
fn the_error_of_the_publisher_comes_back(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    net.request(subscriber, M::Subscribe(subscribe("a/t")));
    let (track, _) = net.incoming_subscribe(publisher);
    let error = RequestError::new(RequestErrorCode::UNAUTHORIZED, "no");
    net.send(publisher, track, M::RequestError(error));
    let (_, M::RequestError(error)) = net.message(subscriber) else {
        panic!("no error");
    };
    assert_eq!(error.error_code, RequestErrorCode::UNAUTHORIZED);
    assert_eq!(error.reason_phrase, "the publisher has refused: no");
    assert_eq!(net.relay.num_tracks(), 0);
    net.finish();
}

/// The subscription is for others too (5.1.3, 9.20.3).
#[rstest]
fn settings_of_one_subscriber_are_not_for_the_publisher(
    #[values(Draft18, Draft22)] version: Version,
) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    let mut request = subscribe("a/t");
    request.params.priority = Some(3);
    request.params.group_order = Some(GroupOrder::NewestFirst);
    request.params.object_delivery_timeout = Some(ms(100));
    request.params.subgroup_delivery_timeout = Some(ms(200));
    net.request(subscriber, M::Subscribe(request));
    let (_, request) = net.incoming_subscribe(publisher);
    let expected = SubscribeParameters::default().with_filter(LocationFilter::NextObject);
    assert_eq!(request.params, expected);
    net.finish();
}

/// Our session refuses the track, and the others learn why (3.7).
#[rstest]
fn a_mandatory_property_that_the_relay_does_not_know(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    net.request(subscriber, M::Subscribe(subscribe("a/t")));
    let (track, _) = net.incoming_subscribe(publisher);
    let ok = SubscribeOk::default().with_extensions(properties(0x4000, 1));
    net.send(publisher, track, M::SubscribeOk(ok));
    let expected = RequestErrorCode::UNSUPPORTED_EXTENSION;
    assert_eq!(net.error(subscriber), expected);
    assert!(net.is_cancelled(publisher, track));

    net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(0, 0))),
    );
    let (id, _) = net.incoming_fetch(publisher);
    let ok = FetchOk::new(at(0, 1), false).with_extensions(properties(0x4000, 1));
    net.send(publisher, id, M::FetchOk(ok));
    assert_eq!(net.error(subscriber), expected);
    assert!(net.is_cancelled(publisher, id));

    let publish = PublishRequest::new(name("a/u")).with_extensions(properties(0x4000, 1));
    net.request(publisher, M::Publish(publish));
    assert_eq!(net.error(publisher), expected);
    assert_eq!(net.relay.num_tracks(), 0);
    net.finish();
}

/// The longest namespace counts, and the last publisher of it. The others are there for later.
#[test]
fn the_best_publisher_is_asked_and_the_next_one_takes_over() {
    let mut net = Net::new();
    let short = net.publisher(Draft22, "a");
    let old = net.publisher(Draft18, "a/b");
    let new = net.publisher(Draft22, "a/b");
    net.publisher(Draft22, "a/b/c");
    net.publisher(Draft22, "x");
    let subscriber = net.connect(Draft22);
    let subscription = net.request(subscriber, M::Subscribe(subscribe("a/b/t")));
    let (track, _) = net.incoming_subscribe(new);
    let error = RequestError::new(RequestErrorCode::INTERNAL_ERROR, "no");
    net.send(new, track, M::RequestError(error));
    let (track, _) = net.incoming_subscribe(old);
    net.send(old, track, subscribe_ok(None));
    net.subscribe_ok(subscriber, subscription);
    net.begin(old, track, S, 0);
    net.object(old, track, S, 0, 0, "a");
    net.disconnect(old);
    // An object has come, so the others may try again.
    let (track, _) = net.incoming_subscribe(new);
    net.send(new, track, subscribe_ok(Some(at(0, 1))));
    net.group(new, track, 1, &["b"]);
    net.disconnect(new);
    let (track, _) = net.incoming_subscribe(short);
    net.send(short, track, subscribe_ok(None));
    net.group(short, track, 2, &["c"]);
    net.disconnect(short);
    assert_eq!(
        net.received(subscriber, subscription),
        [
            "0: 0=a reset SESSION_CLOSED",
            "1: 0=b end",
            "2: 0=c end",
            "INTERNAL_ERROR"
        ]
    );
    net.finish();
}

#[test]
fn a_session_is_not_asked_for_its_own_request() {
    let mut net = Net::new();
    let publisher = net.publisher(Draft22, "a");
    net.request(publisher, M::Subscribe(subscribe("a/t")));
    assert_eq!(net.error(publisher), RequestErrorCode::DOES_NOT_EXIST);
    let range = objects(at(0, 0), at(0, 1));
    net.request(publisher, fetch("a/t", range));
    assert_eq!(net.error(publisher), RequestErrorCode::DOES_NOT_EXIST);
    net.finish();
}

/// Nobody wants data, so the publisher does not send any. Whoever starts again gets the answer
/// when the publisher has said where the track is now.
#[rstest]
fn a_track_that_nobody_wants_now_is_paused(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(Draft18, Draft22)] subscriber: Version,
) {
    let mut net = Net::new();
    let (publisher, track, first, one) = net.pair(publisher, subscriber);
    let second = net.connect(Draft22);
    let (two, _) = net.subscribed(second, paused("a/t"));
    net.update(first, one, forward(false));
    assert!(matches!(net.message(first), (_, M::RequestUpdateOk(_))));
    let update = net.incoming_update(publisher);
    assert_eq!(
        (update.existing_request_id, update.params),
        (track, forward(false))
    );

    let update = net.update(second, two, forward(true));
    let third = net.connect(Draft22);
    let three = net.request(third, M::Subscribe(subscribe("a/t")));
    assert!(net.is_quiet(second) && net.is_quiet(third));
    let (resume, M::RequestUpdate(request)) = net.message(publisher) else {
        panic!("no update");
    };
    assert_eq!(request.params, forward(true));
    let ok = RequestUpdateOk::default().with_largest(at(7, 7));
    net.send(publisher, resume, M::RequestUpdateOk(ok.clone()));
    assert_eq!(net.message(second), (update, M::RequestUpdateOk(ok)));
    assert_eq!(net.subscribe_ok(third, three).largest, Some(at(7, 7)));
    net.group(publisher, track, 8, &["a"]);
    for (link, id, expected) in [(first, one, 0), (second, two, 1), (third, three, 1)] {
        assert_eq!(net.received(link, id).len(), expected);
    }
    net.finish();
}

#[test]
fn a_paused_subscriber_starts_a_paused_subscription() {
    let mut net = Net::new();
    let publisher = net.publisher(Draft22, "a");
    let subscriber = net.connect(Draft22);
    let one = net.request(subscriber, M::Subscribe(paused("a/t")));
    let (track, request) = net.incoming_subscribe(publisher);
    assert_eq!(request.params.forward, Some(false));
    net.send(publisher, track, subscribe_ok(Some(at(2, 2))));
    assert_eq!(net.subscribe_ok(subscriber, one).largest, Some(at(2, 2)));
    net.finish();
}

/// 9.20.18: the publisher hears each new group once.
#[test]
fn requests_for_a_new_group_go_to_the_publisher_once() {
    let mut net = Net::new();
    let publisher = net.publisher(Draft22, "a");
    let mut links = Vec::new();
    for group in [2, 5, 5] {
        let link = net.connect(Draft22);
        let mut request = subscribe("a/t");
        request.params.new_group_request = Some(group);
        links.push((link, net.request(link, M::Subscribe(request))));
    }
    // The first one was alone then.
    let (track, request) = net.incoming_subscribe(publisher);
    assert_eq!(request.params.new_group_request, Some(2));
    let ok = SubscribeOk::default()
        .with_largest(at(1, 0))
        .with_extensions(properties(property::DYNAMIC_GROUPS, 1));
    net.send(publisher, track, M::SubscribeOk(ok));
    assert_eq!(net.incoming_update(publisher).params, new_group(5));
    let (link, id) = links[0];
    for group in [3, 5, 0] {
        net.messages(link);
        net.update(link, id, new_group(group));
        assert!(matches!(net.message(link), (_, M::RequestUpdateOk(_))));
        assert!(net.is_quiet(publisher), "{group}");
    }
    net.group(publisher, track, 6, &["a"]);
    net.update(link, id, new_group(7));
    assert_eq!(net.incoming_update(publisher).params, new_group(7));
    net.finish();
}

#[test]
fn properties_of_the_track_can_be_left_out() {
    let mut net = Net::new();
    let extensions = properties(property::MAX_CACHE_DURATION, 60_000);
    let publisher = net.connect(Draft22);
    let publish = PublishRequest::new(name("a/t"))
        .with_extensions(extensions.clone())
        .with_largest(at(0, 0));
    let track = net.published_as(publisher, publish);
    // Somebody who keeps the publisher awake.
    let link = net.connect(Draft22);
    let first = net.request(link, M::Subscribe(subscribe("a/t")));
    assert_eq!(net.incoming_update(publisher).params, forward(true));
    net.subscribe_ok(link, first);
    for (include, expected) in [(None, &extensions), (Some(false), &Extensions::new())] {
        let link = net.connect(Draft22);
        let mut request = subscribe("a/t");
        request.params.include_properties = include;
        assert_eq!(net.subscribed(link, request).1.extensions, expected);
        let mut status = TrackStatus::new(name("a/t"));
        status.params.include_properties = include;
        net.request(link, M::TrackStatus(status));
        let (_, M::TrackStatusOk(ok)) = net.message(link) else {
            panic!("no answer");
        };
        assert_eq!(
            (ok.largest, &ok.track_properties),
            (Some(at(0, 0)), expected)
        );
        let mut tracks = SubscribeTracks::new(namespace("a"));
        tracks.params.include_properties = include;
        let link = net.connect(Draft22);
        net.request(link, M::SubscribeTracks(tracks));
        assert_eq!(net.incoming_publish(link).1.extensions, expected);
    }
    net.group(publisher, track, 1, &["a"]);
    for (include, expected) in [(None, &extensions), (Some(false), &Extensions::new())] {
        let link = net.connect(Draft22);
        let mut request = Fetch::new(name("a/t"));
        request.params.filter = Some(objects(at(1, 0), at(1, 0)));
        request.params.include_properties = include;
        net.request(link, M::Fetch(request));
        let (_, M::FetchOk(ok)) = net.message(link) else {
            panic!("no answer");
        };
        assert_eq!(ok.extensions, expected);
    }
    net.finish();
}

// ---------------------------------------------------------------------------
// Rendezvous

fn patient(track: &str, timeout: Duration) -> SubscribeRequest {
    let mut request = subscribe(track);
    request.params.rendezvous_timeout = Some(timeout);
    request
}

#[rstest]
fn a_subscriber_may_come_before_its_publisher(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] with_publish: bool,
) {
    let mut net = Net::new();
    let subscriber = net.connect(version);
    let one = net.request(subscriber, M::Subscribe(patient("a/t", ms(500))));
    net.wait(ms(400));
    assert!(net.is_quiet(subscriber));
    let publisher = net.connect(version);
    let track = if with_publish {
        net.published(publisher, "a/t")
    } else {
        net.publish_namespace(publisher, "x");
        assert!(net.is_quiet(publisher));
        // The SUBSCRIBE comes with the answer.
        let request = M::PublishNamespace(PublishNamespace::new(namespace("a")));
        net.request(publisher, request);
        let messages = net.messages(publisher);
        let mut subscribes = messages.iter();
        let track = subscribes.find_map(|(id, message)| match message {
            M::Subscribe(_) => Some(*id),
            _ => None,
        });
        assert_eq!(messages.len(), 2, "{messages:?}");
        let track = track.expect("no SUBSCRIBE");
        net.send(publisher, track, subscribe_ok(None));
        track
    };
    net.subscribe_ok(subscriber, one);
    net.group(publisher, track, 0, &["a"]);
    net.wait(ms(400));
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    net.finish();
}

#[test]
fn a_subscriber_waits_only_for_a_while() {
    let settings = RelaySettings {
        max_rendezvous_timeout: ms(1000),
        ..RelaySettings::default()
    };
    let mut net = Net::with(settings);
    let subscriber = net.connect(Draft22);
    for request in [subscribe("a/t"), patient("a/t", ms(0))] {
        net.request(subscriber, M::Subscribe(request));
        assert_eq!(net.error(subscriber), RequestErrorCode::DOES_NOT_EXIST);
    }
    net.request(subscriber, M::Subscribe(patient("a/t", ms(300))));
    net.wait(ms(299));
    assert!(net.is_quiet(subscriber));
    net.wait(ms(1));
    assert_eq!(net.error(subscriber), RequestErrorCode::TIMEOUT);
    // The relay does not wait as long as the subscriber would.
    net.request(subscriber, M::Subscribe(patient("a/t", ms(9000))));
    net.wait(ms(1000));
    assert_eq!(net.error(subscriber), RequestErrorCode::TIMEOUT);
    // It goes away before.
    let one = net.request(subscriber, M::Subscribe(patient("a/t", ms(300))));
    net.cancel(subscriber, one);
    assert_eq!(net.relay.num_tracks(), 0);
    net.wait(ms(1000));
    assert!(net.is_quiet(subscriber));
    net.finish();
}

/// The publisher has a namespace, and publishes a track of it at the moment when we subscribe. It
/// has to refuse our SUBSCRIBE (5.1), and that can be here before the PUBLISH.
#[rstest]
fn a_refusal_may_be_faster_than_the_publish(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_patient: bool,
) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let request = if is_patient {
        patient("a/t", ms(9000))
    } else {
        subscribe("a/t")
    };
    let subscriber = net.connect(version);
    let one = net.request(subscriber, M::Subscribe(request));
    let (track, _) = net.message(publisher);
    net.send(publisher, track, refused(DUPLICATE));
    assert!(net.is_quiet(subscriber));
    // It waits like the first one.
    let late = net.connect(version);
    let two = net.request(late, M::Subscribe(subscribe("a/t")));
    net.wait(ms(1000));
    assert!(net.is_quiet(subscriber) && net.is_quiet(late));
    let track = net.published(publisher, "a/t");
    net.subscribe_ok(subscriber, one);
    net.subscribe_ok(late, two);
    net.group(publisher, track, 0, &["a"]);
    net.wait(ms(5000));
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    assert_eq!(net.received(late, two), ["0: 0=a end"]);
    net.finish();
}

/// It says that there is a subscription, but nothing comes.
#[rstest]
fn nobody_waits_for_ever_after_a_refusal(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    net.request(subscriber, M::Subscribe(patient("a/t", ms(9000))));
    let (track, _) = net.message(publisher);
    net.send(publisher, track, refused(DUPLICATE));
    net.wait(ms(1999));
    assert!(net.is_quiet(subscriber));
    net.wait(ms(1));
    assert_eq!(net.error(subscriber), DUPLICATE);
    assert_eq!(net.relay.num_tracks(), 0);

    // Whoever goes away before that leaves nothing behind.
    let one = net.request(subscriber, M::Subscribe(subscribe("a/t")));
    let (track, _) = net.message(publisher);
    net.send(publisher, track, refused(DUPLICATE));
    net.cancel(subscriber, one);
    assert_eq!(net.relay.num_tracks(), 0);

    // Another publisher takes over at once.
    let one = net.request(subscriber, M::Subscribe(subscribe("a/t")));
    let (track, _) = net.message(publisher);
    net.send(publisher, track, refused(DUPLICATE));
    let other = net.connect(version);
    let request = M::PublishNamespace(PublishNamespace::new(namespace("a")));
    net.request(other, request);
    let messages = net.messages(other);
    let mut messages = messages.iter();
    let track = messages.find(|(_, message)| matches!(message, M::Subscribe(_)));
    net.send(other, track.expect("no SUBSCRIBE").0, subscribe_ok(None));
    net.subscribe_ok(subscriber, one);
    net.wait(ms(3000));
    assert!(net.is_quiet(subscriber));
    net.finish();
}

// ---------------------------------------------------------------------------
// PUBLISH and SUBSCRIBE_TRACKS

#[rstest]
fn a_published_track_goes_to_whoever_wants_it(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(Draft18, Draft22)] subscriber: Version,
) {
    let mut net = Net::new();
    let early = net.connect(subscriber);
    net.subscribe_tracks(early, "a");
    let other = net.connect(subscriber);
    net.subscribe_tracks(other, "b");
    let publisher = net.connect(publisher);
    net.subscribe_tracks(publisher, "a");
    net.messages(publisher);
    let publish = PublishRequest::new(name("a/t")).with_largest(at(1, 1));
    let track = net.published_as(publisher, publish);
    let (one, request) = net.incoming_publish(early);
    assert_eq!(request.full_track_name, name("a/t"));
    assert_eq!(request.largest, Some(at(1, 1)));
    net.send(early, one, M::PublishOk(PublishOk::default()));
    net.group(publisher, track, 2, &["a"]);
    let late = net.connect(subscriber);
    net.subscribe_tracks(late, "a");
    let (two, request) = net.incoming_publish(late);
    assert_eq!(request.largest, Some(at(2, 0)));
    net.send(late, two, M::PublishOk(PublishOk::default()));
    net.group(publisher, track, 3, &["b"]);
    assert_eq!(net.received(early, one), ["2: 0=a end", "3: 0=b end"]);
    assert_eq!(net.received(late, two), ["3: 0=b end"]);
    // Nobody else has got it, and its publisher neither.
    assert_eq!(net.messages(other).len(), 1);
    assert!(net.is_quiet(publisher));
    net.end(publisher, track, TRACK_ENDED);
    assert_eq!(net.received(late, two), ["3: 0=b end", "TRACK_ENDED"]);
    assert_eq!(net.relay.num_tracks(), 0);
    net.finish();
}

/// The publisher of a track that nobody wants does not send it.
#[rstest]
fn a_track_can_be_published_before_anybody_wants_it(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.connect(version);
    let track = net.request(publisher, M::Publish(PublishRequest::new(name("a/t"))));
    let messages = net.messages(publisher);
    match (version, &messages[..]) {
        (Draft18, [(_, M::PublishOk(ok))]) => assert_eq!(ok.params.forward, Some(false)),
        (_, [(_, M::PublishOk(_)), (id, M::RequestUpdate(update))]) => {
            assert_eq!(update.params, forward(false));
            net.send(
                publisher,
                *id,
                M::RequestUpdateOk(RequestUpdateOk::default()),
            );
        }
        _ => panic!("{messages:?}"),
    }
    assert_eq!(net.relay.num_tracks(), 1);
    let subscriber = net.connect(version);
    let one = net.request(subscriber, M::Subscribe(subscribe("a/t")));
    assert_eq!(net.incoming_update(publisher).params, forward(true));
    net.subscribe_ok(subscriber, one);
    net.group(publisher, track, 0, &["a"]);
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    // It stays, because nobody could ask for it again.
    net.cancel(subscriber, one);
    assert_eq!(net.incoming_update(publisher).params, forward(false));
    assert_eq!(net.relay.num_tracks(), 1);
    net.finish();
}

/// The first objects can overtake the answer that says where the track is. Nobody misses them. If
/// there are too many, the subscriber gets its own answer without it.
#[rstest]
fn nothing_is_lost_when_the_publisher_begins_before_its_answer(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_too_much: bool,
) {
    let mut net = Net::new();
    let publisher = net.connect(version);
    let track = net.published(publisher, "a/t");
    let subscriber = net.connect(version);
    let mut request = subscribe("a/t");
    request.params.filter = Some(LocationFilter::RelativeStart(0));
    let one = net.request(subscriber, M::Subscribe(request));
    let (resume, M::RequestUpdate(_)) = net.message(publisher) else {
        panic!("no update");
    };
    net.delay_answers(publisher, true);
    net.send(
        publisher,
        resume,
        M::RequestUpdateOk(RequestUpdateOk::default()),
    );
    let text = "a".repeat(if is_too_much { 100_000 } else { 10 });
    net.group(publisher, track, 0, &[&text]);
    assert_eq!(net.is_quiet_so_far(subscriber), !is_too_much);
    net.delay_answers(publisher, false);
    assert_eq!(net.subscribe_ok(subscriber, one).largest, None);
    net.group(publisher, track, 1, &["b"]);
    let received = net.received(subscriber, one);
    assert_eq!(received.len(), 2);
    assert!(received[0].starts_with("0: 0=") && received[0].ends_with(" end"));
    assert_eq!(received[1], "1: 0=b end");
    net.finish();
}

/// Its SUBSCRIBE has waited for the track, so there is no PUBLISH as well (7.4).
#[test]
fn nobody_gets_a_track_twice() {
    let mut net = Net::new();
    let subscriber = net.connect(Draft22);
    net.subscribe_tracks(subscriber, "a");
    net.messages(subscriber);
    let one = net.request(subscriber, M::Subscribe(patient("a/t", ms(500))));
    let publisher = net.connect(Draft22);
    net.published(publisher, "a/t");
    net.subscribe_ok(subscriber, one);
    let other = net.published(publisher, "a/u");
    net.incoming_publish(subscriber);
    net.end(publisher, other, TRACK_ENDED);
    net.finish();
}

#[test]
fn a_subscriber_can_decline_an_offer() {
    let mut net = Net::new();
    let subscriber = net.connect(Draft22);
    net.subscribe_tracks(subscriber, "a");
    let publisher = net.connect(Draft22);
    let track = net.published(publisher, "a/t");
    let (offer, _) = net.incoming_publish(subscriber);
    let error = RequestError::new(RequestErrorCode::UNINTERESTED, "no");
    net.send(subscriber, offer, M::RequestError(error));
    assert_eq!(net.incoming_update(publisher).params, forward(false));
    assert!(!net.is_cancelled(publisher, track));
    net.finish();
}

#[test]
fn offers_may_be_paused() {
    let mut net = Net::new();
    let subscriber = net.connect(Draft22);
    let request = SubscribeTracks::new(namespace("a"))
        .with_params(SubscribeTracksParameters::default().with_forward(false));
    let all = net.request(subscriber, M::SubscribeTracks(request));
    let publisher = net.connect(Draft18);
    let track = net.request(publisher, M::Publish(PublishRequest::new(name("a/t"))));
    let (_, M::PublishOk(ok)) = net.message(publisher) else {
        panic!("no answer");
    };
    assert_eq!(ok.params.forward, Some(false));
    let (one, request) = net.incoming_publish(subscriber);
    assert_eq!(request.params.forward, Some(false));
    net.send(subscriber, one, M::PublishOk(PublishOk::default()));
    net.update(subscriber, one, forward(true));
    assert_eq!(net.incoming_update(publisher).params, forward(true));
    net.group(publisher, track, 0, &["a"]);
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    // From now on, they are not.
    net.update(subscriber, all, forward(true));
    net.messages(subscriber);
    net.published(publisher, "a/u");
    assert_eq!(net.incoming_publish(subscriber).1.params.forward, None);
    net.finish();
}

#[test]
fn a_new_prefix_brings_only_new_tracks() {
    let mut net = Net::new();
    let publisher = net.connect(Draft22);
    let subscriber = net.connect(Draft22);
    let tracks = net.subscribe_tracks(subscriber, "a/b");
    for track in ["a/t", "a/b/t", "x/t"] {
        net.request(publisher, M::Publish(PublishRequest::new(name(track))));
    }
    assert_eq!(
        net.incoming_publish(subscriber).1.full_track_name,
        name("a/b/t")
    );
    let params = RequestUpdateParameters::default().with_track_namespace_prefix(namespace("a"));
    net.update(subscriber, tracks, params);
    // The publisher has to send again before the relay can tell where the track is.
    net.answer_updates(publisher);
    assert_eq!(
        net.incoming_publish(subscriber).1.full_track_name,
        name("a/t")
    );
    net.finish();
}

/// The one who comes last has the track. The subscribers go on, and what the new one sends again
/// is left out.
#[rstest]
fn a_new_publisher_takes_the_place_of_the_old_one(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let subscriber = net.connect(version);
    net.subscribe_tracks(subscriber, "a");
    let old = net.connect(version);
    let track = net.published(old, "a/t");
    let (one, _) = net.incoming_publish(subscriber);
    net.send(subscriber, one, M::PublishOk(PublishOk::default()));
    net.group(old, track, 0, &["a", "b"]);
    net.begin(old, track, S, 1);
    net.object(old, track, S, 1, 0, "c");
    let new = net.connect(version);
    let again = net.published(new, "a/t");
    assert!(net.is_cancelled(old, track));
    assert!(net.is_quiet(subscriber));
    net.group(new, again, 0, &["a", "b"]);
    net.group(new, again, 1, &["c", "d"]);
    assert_eq!(
        net.received(subscriber, one),
        ["0: 0=a 1=b end", "1: 0=c reset CANCELLED", "1: 1=d end"]
    );
    // The old one goes, which changes nothing.
    net.disconnect(old);
    net.group(new, again, 2, &["e"]);
    assert_eq!(net.received(subscriber, one).len(), 4);
    net.finish();
}

/// With `FirstWins`, nobody can take a track away from its publisher. The second one may try again
/// when the first one has gone.
#[rstest]
fn the_first_publisher_keeps_its_track(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_wanted: bool,
) {
    let mut net = Net::with(first_wins());
    let old = net.connect(version);
    let track = net.published(old, "a/t");
    let subscriber = net.connect(version);
    let subscription = is_wanted.then(|| {
        let one = net.request(subscriber, M::Subscribe(subscribe("a/t")));
        net.answer_updates(old);
        net.subscribe_ok(subscriber, one);
        one
    });
    let new = net.connect(version);
    net.request(new, M::Publish(PublishRequest::new(name("a/t"))));
    assert_eq!(net.error(new), RequestErrorCode::UNINTERESTED);
    assert!(!net.is_cancelled(old, track) && net.is_quiet(old));
    // Other tracks are free.
    net.published(new, "a/u");

    if let Some(one) = subscription {
        net.group(old, track, 0, &["a"]);
        assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    }
    net.disconnect(old);
    net.published(new, "a/t");
    net.finish();
}

/// It is the same publisher, which may have lost its state. Draft 18 has only one subscription to
/// a track in a session, so there the session refuses the second one.
#[rstest]
#[case::first(first_wins())]
#[case::last(RelaySettings::default())]
fn a_publisher_may_replace_itself(#[case] settings: RelaySettings) {
    let mut net = Net::with(settings);
    let publisher = net.connect(Draft22);
    let old = net.published(publisher, "a/t");
    let new = net.published(publisher, "a/t");
    assert!(net.is_cancelled(publisher, old));
    let subscriber = net.connect(Draft22);
    let one = net.request(subscriber, M::Subscribe(subscribe("a/t")));
    net.answer_updates(publisher);
    net.subscribe_ok(subscriber, one);
    net.group(publisher, new, 0, &["a"]);
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    net.finish();
}

/// A publisher that the relay has asked is as good as one that has come by itself. But before its
/// answer, nobody has the track.
#[rstest]
fn a_publisher_that_was_asked_keeps_its_track_too(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] has_answered: bool,
) {
    let mut net = Net::with(first_wins());
    let first = net.publisher(version, "a");
    let subscriber = net.connect(version);
    net.request(subscriber, M::Subscribe(subscribe("a/t")));
    let (track, _) = net.incoming_subscribe(first);
    if has_answered {
        net.send(first, track, subscribe_ok(None));
    }
    let second = net.connect(version);
    if has_answered {
        net.request(second, M::Publish(PublishRequest::new(name("a/t"))));
        assert_eq!(net.error(second), RequestErrorCode::UNINTERESTED);
    } else {
        net.published(second, "a/t");
    }
    assert_eq!(net.is_cancelled(first, track), !has_answered);
    net.finish();
}

fn first_wins() -> RelaySettings {
    RelaySettings {
        publisher_policy: PublisherPolicy::FirstWins,
        ..RelaySettings::default()
    }
}

#[test]
fn only_what_is_allowed_can_be_published() {
    let settings = RelaySettings {
        allowed_namespace_prefix: namespace("a/b"),
        ..RelaySettings::default()
    };
    let mut net = Net::with(settings);
    let publisher = net.connect(Draft22);
    net.publish_namespace(publisher, "a/b");
    net.published(publisher, "a/b/c/t");
    net.messages(publisher);
    for request in [
        M::PublishNamespace(PublishNamespace::new(namespace("a"))),
        M::Publish(PublishRequest::new(name("a/c/t"))),
    ] {
        net.request(publisher, request);
        assert_eq!(net.error(publisher), RequestErrorCode::UNAUTHORIZED);
    }
    net.finish();
}

// ---------------------------------------------------------------------------
// Namespaces

fn suffixes(messages: &[(RequestId, M)]) -> Vec<String> {
    let text = |suffix: &TrackNamespace| {
        let fields = suffix.0.iter().map(|field| String::from_utf8_lossy(field));
        fields.collect::<Vec<_>>().join("/")
    };
    let reports = messages.iter().filter_map(|(_, message)| match message {
        M::Namespace(namespace) => Some(format!("+{}", text(&namespace.track_namespace_suffix))),
        M::NamespaceDone(done) => Some(format!("-{}", text(&done.track_namespace_suffix))),
        _ => None,
    });
    reports.collect()
}

#[rstest]
fn namespaces_come_and_go(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let one = net.publisher(version, "a/b");
    net.publish_namespace(one, "x");
    let watcher = net.connect(version);
    let request = SubscribeNamespace::new(namespace("a"));
    let watch = net.request(watcher, M::SubscribeNamespace(request));
    assert_eq!(suffixes(&net.messages(watcher)), ["+b"]);
    let two = net.connect(version);
    let twice = net.publish_namespace(two, "a/b");
    net.publish_namespace(two, "a/c");
    // Its own ones, it knows.
    net.publish_namespace(watcher, "a/d");
    assert_eq!(suffixes(&net.messages(watcher)), ["+c"]);
    net.disconnect(one);
    assert!(net.is_quiet(watcher), "the other one still has it");
    net.cancel(two, twice);
    assert_eq!(suffixes(&net.messages(watcher)), ["-b"]);

    let mut params =
        RequestUpdateParameters::default().with_track_namespace_prefix(namespace("a/e"));
    net.update(watcher, watch, params.clone());
    assert_eq!(net.messages(watcher).len(), 1);
    net.publish_namespace(two, "a/e/f");
    assert_eq!(suffixes(&net.messages(watcher)), ["+f"]);
    params.track_namespace_prefix = Some(namespace("a"));
    net.update(watcher, watch, params);
    // It knows a/e/f already.
    assert_eq!(suffixes(&net.messages(watcher)), ["+c"]);
    net.finish();
}

/// So many that the relay has to wait for the subscriber. It gets all of them nevertheless.
#[rstest]
fn a_long_list_of_namespaces(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.connect(version);
    let names = (0..150).map(|index| format!("{index}{}", "x".repeat(4_000)));
    let mut names: Vec<_> = names.collect();
    for name in &names {
        net.publish_namespace(publisher, &format!("a/{name}"));
    }
    let watcher = net.connect(version);
    net.stop_reading_answers(watcher, true);
    let request = SubscribeNamespace::new(namespace("a"));
    net.request(watcher, M::SubscribeNamespace(request));
    assert_eq!(net.messages(watcher), []);
    net.stop_reading_answers(watcher, false);
    let mut reported = suffixes(&net.messages(watcher));
    reported.sort();
    names.iter_mut().for_each(|name| name.insert(0, '+'));
    names.sort();
    assert!(reported == names, "{} of them", reported.len());
    net.finish();
}

/// It takes no new requests, but goes on with the old ones.
#[test]
fn a_publisher_that_goes_away_gets_no_new_subscriptions() {
    let mut net = Net::new();
    let (publisher, track, subscriber, one) = net.pair(Draft22, Draft22);
    let goaway = Command::Goaway(Goaway::new("", Some(ms(10_000))));
    let client = &mut net.links[publisher].client;
    sansio::Protocol::handle_event(client, Timed::new(net.now, goaway)).unwrap();
    net.run();
    let other = net.connect(Draft22);
    net.request(other, M::Subscribe(subscribe("a/u")));
    assert_eq!(net.error(other), RequestErrorCode::DOES_NOT_EXIST);
    net.group(publisher, track, 0, &["a"]);
    assert_eq!(net.received(subscriber, one), ["0: 0=a end"]);
    net.finish();
}

#[rstest]
fn the_status_of_a_track_comes_from_its_publisher(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    let status = |track| M::TrackStatus(TrackStatus::new(name(track)));
    net.request(subscriber, status("b/t"));
    assert_eq!(net.error(subscriber), RequestErrorCode::DOES_NOT_EXIST);
    let one = net.request(subscriber, status("a/t"));
    let (request, M::TrackStatus(_)) = net.message(publisher) else {
        panic!("no request");
    };
    let ok = TrackStatusOk::default().with_largest(at(4, 2));
    net.send(publisher, request, M::TrackStatusOk(ok.clone()));
    assert_eq!(net.message(subscriber), (one, M::TrackStatusOk(ok)));
    net.request(subscriber, status("a/t"));
    net.disconnect(publisher);
    assert_eq!(net.error(subscriber), RequestErrorCode::INTERNAL_ERROR);
    net.finish();
}

// ---------------------------------------------------------------------------
// FETCH and fills

/// Tiny objects out of the cache are many actions. A live object of another session does not wait
/// for them, and a program does not have to do all of them at once.
#[test]
fn a_live_object_does_not_wait_for_large_fetches() {
    const FETCHES: usize = 8;
    let mut net = Net::new();
    let (publisher, track, ..) = net.pair(Draft22, Draft22);
    let fetchers: Vec<_> = (0..FETCHES).map(|_| net.connect(Draft22)).collect();
    // It comes last, if they go by their IDs.
    let live = net.connect(Draft22);
    net.request(live, M::Subscribe(subscribe("a/live")));
    let (live_track, _) = net.incoming_subscribe(publisher);
    net.send(publisher, live_track, subscribe_ok(None));
    let objects = vec!["x"; 3000];
    net.group(publisher, track, 0, &objects);

    // All at the same time. From here on, the sessions are only numbers.
    let (now, mut relay) = (net.now, net.relay);
    let request_id = RequestId::Peer(0);
    for link in &fetchers {
        let message = fetch("a/t", LocationFilter::None);
        let event = Event::Control {
            request_id,
            message,
        };
        let event = SessionMessage::new(SessionId(*link as u64), event);
        relay.handle_event(Timed::new(now, event)).unwrap();
    }
    // The streams begin, and then all of them have room.
    let mut streams = Vec::new();
    let has_more = relay.flush(now, 100, |session_id, action| {
        if let RelayAction::Data(data) = action.message {
            streams.push((session_id, data.item.data_stream_id().unwrap()));
        }
        Ok(())
    });
    assert!(!has_more && streams.len() == FETCHES);
    for (session_id, data_stream_id) in streams {
        let event = Event::FlowControl {
            request_id,
            data_stream_id,
            state: FlowControlState::Unblocked,
        };
        let event = SessionMessage::new(session_id, event);
        relay.handle_event(Timed::new(now, event)).unwrap();
    }
    let datagram = TrackItem::Datagram {
        header: ObjectHeader::new(0, 0),
        payload: "now".into(),
        last_in_group: false,
        at: now,
    };
    // The second request of the relay there.
    let datagram = TrackData::new(RequestId::Local(2), datagram);
    let datagram = SessionMessage::new(SessionId(publisher as u64), datagram);
    relay.handle_read(Timed::new(now, datagram)).unwrap();
    let (mut rounds, mut actions, mut live_at) = (1, 0, None);
    while relay.flush(now, 100, |session_id, action| {
        actions += 1;
        if session_id.0 == live as u64 && matches!(action.message, RelayAction::Data(_)) {
            live_at.get_or_insert(actions);
        }
        Ok(())
    }) {
        rounds += 1;
    }
    // A header and a payload for each object, the end of each FETCH, and the live object.
    assert_eq!(actions, FETCHES * 6001 + 1);
    assert_eq!(rounds, actions / 100 + 1);
    // At most one turn for each of the others.
    let live_at = live_at.expect("it comes some time");
    assert!(live_at <= FETCHES * 64 + 1, "{live_at}");
}

/// What was live comes from the cache, and the publisher hears nothing of it.
#[rstest]
fn a_fetch_is_served_from_the_cache(
    #[values(Draft18, Draft22)] version: Version,
    #[values(GroupOrder::OldestFirst, GroupOrder::NewestFirst)] order: GroupOrder,
) {
    let mut net = Net::new();
    let (publisher, track, subscriber, _) = net.pair(Draft22, version);
    net.group(publisher, track, 0, &["a", "b"]);
    net.group(publisher, track, 1, &["c", "d"]);
    let request = Fetch::new(name("a/t")).with_params(
        FetchParameters::default()
            .with_filter(LocationFilter::None)
            .with_group_order(order),
    );
    let one = net.request(subscriber, M::Fetch(request));
    let (_, M::FetchOk(ok)) = net.message(subscriber) else {
        panic!("no answer");
    };
    assert_eq!((ok.end_location, ok.end_of_track), (at(1, 1), false));
    let expected = match order {
        GroupOrder::NewestFirst => "fetch: 1.0=c 1.1=d 0.0=a 0.1=b end",
        _ => "fetch: 0.0=a 0.1=b 1.0=c 1.1=d end",
    };
    assert_eq!(net.received(subscriber, one), [expected]);
    assert!(net.is_quiet(publisher));
    // Behind the end.
    net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(2, 0))),
    );
    assert_eq!(net.error(subscriber), RequestErrorCode::INVALID_RANGE);
    net.finish();
}

fn begin_fetch() -> TrackItem {
    TrackItem::BeginFetch { data_stream_id: S }
}

fn end_of_fetch() -> TrackItem {
    TrackItem::EndOfFetch { data_stream_id: S }
}

impl Net {
    /// Answers a FETCH with these objects of one letter each.
    #[track_caller]
    fn answer_fetch(
        &mut self,
        link: usize,
        fetch: RequestId,
        end: AbsoluteLocation,
        found: &[(u64, u64)],
    ) {
        self.send(link, fetch, M::FetchOk(FetchOk::new(end, false)));
        self.write(link, fetch, begin_fetch());
        for (group, id) in found {
            self.object(link, fetch, S, *group, *id, "x");
        }
        self.write(link, fetch, end_of_fetch());
    }
}

/// Only what the cache does not know comes from the publisher, and the next FETCH needs nothing.
#[rstest]
fn the_publisher_fills_the_gaps_of_the_cache(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(Draft18, Draft22)] subscriber: Version,
) {
    let mut net = Net::new();
    let (publisher, track, subscriber, _) = net.pair(publisher, subscriber);
    net.group(publisher, track, 5, &["a", "b"]);
    let one = net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(3, 1))),
    );
    let (id, request) = net.incoming_fetch(publisher);
    // From one location to the end of a group.
    let expected = LocationFilter::AbsoluteStartGroupEnd {
        start: at(3, 1),
        end_group: 4,
    };
    assert_eq!(request.params.filter, Some(expected));
    assert!(net.is_quiet(subscriber));
    net.answer_fetch(publisher, id, at(4, 7), &[(3, 2), (4, 0)]);
    let (_, M::FetchOk(ok)) = net.message(subscriber) else {
        panic!("no answer");
    };
    assert_eq!(ok.end_location, at(5, 1));
    let expected = ["fetch: 3.2=x 4.0=x 5.0=a 5.1=b end"];
    assert_eq!(net.received(subscriber, one), expected);
    // Everything but the end of group 4 is known now.
    let two = net.request(subscriber, fetch("a/t", objects(at(3, 1), at(4, 7))));
    assert_eq!(net.received(subscriber, two), ["fetch: 3.2=x 4.0=x end"]);
    assert!(net.is_quiet(publisher));
    net.finish();
}

/// Nobody has subscribed, so only the publisher knows where the track ends.
#[rstest]
fn a_fetch_works_without_a_subscription(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(LocationFilter::None, LocationFilter::RelativeStart(2))] filter: LocationFilter,
) {
    let mut net = Net::new();
    let publisher = net.publisher(publisher, "a");
    let subscriber = net.connect(Draft22);
    let one = net.request(subscriber, fetch("a/t", filter));
    let largest = at(5, 0);
    let (mut id, mut message) = net.message(publisher);
    if let M::TrackStatus(_) = message {
        // Draft 18 has no FETCH from the end.
        assert_eq!(filter, LocationFilter::RelativeStart(2));
        let ok = TrackStatusOk::default().with_largest(largest);
        net.send(publisher, id, M::TrackStatusOk(ok));
        (id, message) = net.message(publisher);
    }
    assert!(matches!(message, M::Fetch(_)), "{message:?}");
    net.answer_fetch(publisher, id, largest, &[(4, 0), (5, 0)]);
    let (_, M::FetchOk(ok)) = net.message(subscriber) else {
        panic!("no answer");
    };
    assert_eq!(ok.end_location, largest);
    assert_eq!(net.received(subscriber, one), ["fetch: 4.0=x 5.0=x end"]);
    // The publisher goes, but the cache stays.
    net.disconnect(publisher);
    let two = net.request(subscriber, fetch("a/t", objects(at(4, 0), at(5, 0))));
    net.messages(subscriber);
    assert_eq!(net.received(subscriber, two), ["fetch: 4.0=x 5.0=x end"]);
    net.request(subscriber, fetch("a/t", LocationFilter::None));
    assert_eq!(net.error(subscriber), RequestErrorCode::DOES_NOT_EXIST);
    net.finish();
}

/// The first part has an error, or the later part has a hole.
#[rstest]
fn a_publisher_that_does_not_know_leaves_a_hole(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let (publisher, track, subscriber, _) = net.pair(version, version);
    net.group(publisher, track, 1, &["a"]);
    net.group(publisher, track, 3, &["b"]);
    let refuse = |net: &mut Net| {
        let (id, _) = net.incoming_fetch(publisher);
        let error = RequestError::new(RequestErrorCode::NOT_SUPPORTED, "no");
        net.send(publisher, id, M::RequestError(error));
    };
    net.request(subscriber, fetch("a/t", LocationFilter::None));
    refuse(&mut net);
    assert_eq!(net.error(subscriber), RequestErrorCode::NOT_SUPPORTED);
    let two = net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(1, 0))),
    );
    refuse(&mut net);
    net.messages(subscriber);
    let expected = ["fetch: 1.0=a unknown-2.end 3.0=b end"];
    assert_eq!(net.received(subscriber, two), expected);

    // It breaks off in the middle of an object: nobody can go on from there.
    let three = net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(1, 0))),
    );
    let (id, _) = net.incoming_fetch(publisher);
    net.send(publisher, id, M::FetchOk(FetchOk::new(at(2, 5), false)));
    net.write(publisher, id, begin_fetch());
    let begin = TrackItem::BeginObject {
        data_stream_id: S,
        header: ObjectHeader::new(2, 0),
        length: 5,
        at: net.now,
    };
    net.write(publisher, id, begin);
    let payload = TrackItem::ObjectPayload {
        data_stream_id: S,
        payload: "abc".into(),
    };
    net.write(publisher, id, payload);
    let reset = TrackItem::Reset {
        data_stream_id: S,
        code: ResetStreamErrorCode::INTERNAL_ERROR,
    };
    net.write(publisher, id, reset);
    let expected = ["fetch: 1.0=a 2.0=abc reset UNKNOWN_OBJECT_STATUS"];
    assert_eq!(net.received(subscriber, three), expected);
    net.finish();
}

/// The publisher has too little time (9.20.16). At draft 18, the hole has another name.
#[rstest]
#[case(Draft22, "late")]
#[case(Draft18, "unknown")]
fn a_fetch_does_not_wait_for_ever(#[case] version: Version, #[case] hole: &str) {
    let mut net = Net::new();
    let (publisher, track, subscriber, _) = net.pair(version, version);
    net.group(publisher, track, 1, &["a"]);
    net.group(publisher, track, 3, &["b"]);
    let with_timeout = |start, timeout| {
        let request = Fetch::new(name("a/t")).with_params(
            FetchParameters::default()
                .with_filter(LocationFilter::AbsoluteStart(start))
                .with_fill_timeout(ms(timeout)),
        );
        M::Fetch(request)
    };
    let one = net.request(subscriber, with_timeout(at(1, 0), 100));
    let (id, _) = net.incoming_fetch(publisher);
    net.wait(ms(99));
    assert_eq!(net.received(subscriber, one), ["fetch: 1.0=a"]);
    net.wait(ms(1));
    let expected = [format!("fetch: 1.0=a {hole}-2.end 3.0=b end")];
    assert_eq!(net.received(subscriber, one), expected);
    assert!(net.is_cancelled(publisher, id));
    net.messages(subscriber);
    // It does not want to wait at all.
    let two = net.request(subscriber, with_timeout(at(0, 0), 0));
    let expected = [format!("fetch: {hole}-0.end 1.0=a {hole}-2.end 3.0=b end")];
    assert_eq!(net.received(subscriber, two), expected);
    assert!(net.is_quiet(publisher));
    // Nobody knows how much there is.
    net.messages(subscriber);
    let request =
        Fetch::new(name("a/u")).with_params(FetchParameters::default().with_fill_timeout(ms(100)));
    net.request(subscriber, M::Fetch(request));
    net.wait(ms(100));
    assert_eq!(net.error(subscriber), RequestErrorCode::TIMEOUT);
    net.finish();
}

/// The Largest Object is still on its way when somebody asks for it.
#[test]
fn a_fetch_waits_for_an_object_that_is_coming() {
    let mut net = Net::new();
    let (publisher, track, subscriber, _) = net.pair(Draft22, Draft22);
    net.begin(publisher, track, S, 0);
    net.object(publisher, track, S, 0, 0, "a");
    let header = ObjectHeader::new(0, 1).with_subgroup(0);
    let begin = TrackItem::BeginObject {
        data_stream_id: S,
        header,
        length: 2,
        at: net.now,
    };
    net.write(publisher, track, begin);
    let one = net.request(subscriber, fetch("a/t", LocationFilter::None));
    assert_eq!(net.received(subscriber, one), ["fetch: 0.0=a"]);
    let payload = TrackItem::ObjectPayload {
        data_stream_id: S,
        payload: "bc".into(),
    };
    net.write(publisher, track, payload);
    assert_eq!(net.received(subscriber, one), ["fetch: 0.0=a 0.1=bc end"]);
    assert!(net.is_quiet(publisher));
    net.finish();
}

/// The cache has no room for the last two of these objects, so the publisher is asked for them. If
/// a FETCH waited for them instead, it would get them only when the whole track has gone on.
#[test]
fn a_fetch_does_not_wait_for_an_object_that_is_not_cached() {
    let cache = CacheSettings::default()
        // Each object counts with 256 bytes before its first byte has come.
        .with_max_cached_bytes(1000);
    let settings = RelaySettings::default().with_cache(cache);
    let mut net = Net::with(settings);
    let (publisher, track, subscriber, live) = net.pair(Draft22, Draft22);
    for group in 0..5 {
        let stream = DataStreamId::new(group);
        net.begin(publisher, track, stream, group);
        let header = ObjectHeader::new(group, 0).with_subgroup(0);
        let begin = TrackItem::BeginObject {
            data_stream_id: stream,
            header,
            length: 2,
            at: net.now,
        };
        net.write(publisher, track, begin);
    }
    for (group, is_cached) in [(0, true), (2, true), (3, false), (4, false)] {
        let (start, end) = (at(group, 0), at(group, 0));
        let filter = LocationFilter::AbsoluteRange { start, end };
        net.request(subscriber, fetch("a/t", filter));
        assert_eq!(net.is_quiet(publisher), is_cached, "{group}");
        net.messages(publisher);
    }
    // Whoever reads the track gets all of them.
    for group in 0..5 {
        let payload = TrackItem::ObjectPayload {
            data_stream_id: DataStreamId::new(group),
            payload: "xy".into(),
        };
        net.write(publisher, track, payload);
    }
    let expected = (0..5).map(|group| format!("{group}: 0=xy"));
    assert!(net.received(subscriber, live).into_iter().eq(expected));
    net.finish();
}

/// A limit of zero is the same as no cache: every FETCH goes to the publisher.
#[rstest]
#[case::tracks(0, 1, 1)]
#[case::groups(1, 0, 1)]
#[case::bytes(1, 1, 0)]
fn a_limit_of_zero_turns_the_cache_off(
    #[case] max_cached_tracks: usize,
    #[case] max_cached_groups_per_track: usize,
    #[case] max_cached_bytes: usize,
) {
    let settings = RelaySettings {
        cache: Some(CacheSettings {
            max_cached_tracks,
            max_cached_groups_per_track,
            max_cached_bytes,
        }),
        ..RelaySettings::default()
    };
    assert!(MoQRelay::new(Instant::now(), settings).cache().is_none());
}

/// SUBSCRIBE with a fill: what is there already comes first, on its own stream (3.4). Draft 18
/// has a joining FETCH for that.
#[rstest]
fn a_fill_brings_what_is_there_already(
    #[values(Draft18, Draft22)] publisher: Version,
    #[values(Draft18, Draft22)] subscriber: Version,
) {
    let mut net = Net::new();
    let (publisher, track, _, _) = net.pair(publisher, Draft22);
    net.group(publisher, track, 0, &["a"]);
    net.begin(publisher, track, S, 1);
    net.object(publisher, track, S, 1, 0, "b");
    let subscriber = net.connect(subscriber);
    let mut request = subscribe("a/t");
    let fill = FillParameters::default().with_filter(LocationFilter::RelativeStart(1));
    request.params.fill = Some(fill);
    let one = net.request(subscriber, M::Subscribe(request));
    net.object(publisher, track, S, 1, 1, "c");
    let mut received = net.received(subscriber, one);
    received.sort();
    assert_eq!(received, ["1: 1=c", "fill: 1.0=b end"]);
    assert!(net.is_quiet(publisher));
    // The end of the track comes behind the fill.
    let mut late = subscribe("a/t");
    let fill = FillParameters::default().with_filter(LocationFilter::None);
    late.params.fill = Some(fill);
    let link = net.connect(Draft22);
    net.stall(link, true);
    let two = net.request(link, M::Subscribe(late));
    let end = TrackItem::EndOfSubgroup { data_stream_id: S };
    net.write(publisher, track, end);
    net.end(publisher, track, TRACK_ENDED);
    net.stall(link, false);
    assert_eq!(
        net.received(link, two),
        ["fill: 0.0=a 1.0=b 1.1=c end", "TRACK_ENDED"]
    );
    net.finish();
}

/// There is no REQUEST_ERROR for a fill, only a stream that ends at once.
#[test]
fn a_fill_that_fails_is_reset() {
    let mut net = Net::new();
    let publisher = net.publisher(Draft22, "a");
    let subscriber = net.connect(Draft22);
    let mut request = subscribe("a/t");
    let mut fill = FillParameters::default().with_filter(LocationFilter::None);
    request.params.fill = Some(fill.clone());
    let one = net.request(subscriber, M::Subscribe(request));
    let (track, request) = net.incoming_subscribe(publisher);
    // The relay asks for it on its own.
    assert_eq!(request.params.fill, None);
    net.send(publisher, track, subscribe_ok(Some(at(2, 0))));
    let (id, _) = net.incoming_fetch(publisher);
    let error = RequestError::new(RequestErrorCode::INTERNAL_ERROR, "no");
    net.send(publisher, id, M::RequestError(error));
    assert_eq!(
        net.received(subscriber, one),
        ["fill: reset INTERNAL_ERROR"]
    );
    // With an update.
    net.group(publisher, track, 3, &["a"]);
    let mut params = RequestUpdateParameters::default();
    fill.filter = Some(LocationFilter::AbsoluteStart(at(3, 0)));
    params.fill = Some(fill);
    net.update(subscriber, one, params);
    let received = net.received(subscriber, one);
    assert_eq!(received[1..], ["3: 0=a end", "fill: 3.0=a end"]);
    net.finish();
}

#[test]
fn without_a_cache_every_fetch_goes_to_the_publisher() {
    let settings = RelaySettings {
        cache: None,
        ..RelaySettings::default()
    };
    let mut net = Net::with(settings);
    let (publisher, track, subscriber, _) = net.pair(Draft22, Draft22);
    net.group(publisher, track, 0, &["a"]);
    for order in [GroupOrder::OldestFirst, GroupOrder::NewestFirst] {
        let request =
            Fetch::new(name("a/t")).with_params(FetchParameters::default().with_group_order(order));
        let one = net.request(subscriber, M::Fetch(request));
        let (id, _) = net.incoming_fetch(publisher);
        net.answer_fetch(publisher, id, at(0, 0), &[(0, 0)]);
        assert_eq!(net.received(subscriber, one), ["fetch: 0.0=x end"]);
    }
    assert!(net.relay.cache().is_none());
    net.finish();
}

// ---------------------------------------------------------------------------
// Tracks that break the rules

/// 12.1: everybody hears of it, and the cache forgets the track.
#[rstest]
fn a_malformed_track_ends_for_everybody(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let (publisher, track, subscriber, one) = net.pair(version, version);
    net.group(publisher, track, 0, &["a"]);
    let two = net.request(
        subscriber,
        fetch("a/t", LocationFilter::AbsoluteStart(at(0, 0))),
    );
    net.begin(publisher, track, S, 1);
    net.object(publisher, track, S, 1, 0, "b");
    let header = ObjectHeader::new(1, 1)
        .with_subgroup(0)
        // It covers an object that is there.
        .with_extensions(properties(property::PRIOR_OBJECT_ID_GAP, 1));
    net.object_with(publisher, track, S, header, "");
    assert!(net.is_cancelled(publisher, track));
    assert_eq!(net.received(subscriber, two), ["fetch: 0.0=a end"]);
    let received = net.received(subscriber, one);
    assert_eq!(
        received,
        ["0: 0=a end", "1: 0=b reset CANCELLED", "MALFORMED_TRACK"]
    );
    assert_eq!(net.relay.cache().unwrap().num_cached_tracks(), 0);
    net.finish();
}

// ---------------------------------------------------------------------------
// Slow ones

/// The subscriber that does not read costs a limited amount, and nobody else notices.
#[rstest]
fn a_slow_subscriber_does_not_hold_up_the_others(#[values(Draft18, Draft22)] version: Version) {
    let settings = RelaySettings::default()
        .with_forwarder(ForwarderSettings::default().with_max_bytes(100_000))
        .with_cache(CacheSettings::default());
    let mut net = Net::with(settings);
    let (publisher, track, fast, one) = net.pair(Draft22, version);
    let limits = MoQSettings::default()
        .with_buffering_thresholds(BufferingThresholds::default().with_per_session_send(50_000));
    let slow = net.connect_with(version, limits);
    let (two, _) = net.subscribed(slow, subscribe("a/t"));
    net.stall(slow, true);
    let text = "x".repeat(5_000);
    for group in 0..100 {
        net.group(publisher, track, group, &[&text, &text]);
        assert!(waiting_bytes(&net.relay) <= 100_000);
        assert_eq!(net.received(fast, one).len(), group as usize + 1);
    }
    let complete = |received: Vec<String>| received.iter().all(|text| text.ends_with("… 1=… end"));
    assert!(complete(net.received(fast, one)));
    // It reads again: some groups are lost, and the last ones are there.
    net.stall(slow, false);
    let received = net.received(slow, two);
    assert!(received.len() < 60, "{}", received.len());
    assert_eq!(received.last().unwrap(), "99: 0=… 1=… end");
    net.group(publisher, track, 100, &["a"]);
    assert_eq!(net.received(slow, two).last().unwrap(), "100: 0=a end");
    net.finish();
}

/// One object of 5,000 bytes in each group.
fn long_objects(groups: std::ops::Range<u64>, at: Instant) -> VecDeque<TrackItem> {
    let text = Bytes::from("x".repeat(5_000));
    let objects = groups.flat_map(|group| {
        let begin = TrackItem::BeginObject {
            data_stream_id: S,
            header: ObjectHeader::new(group, 0),
            length: 5_000,
            at,
        };
        let payload = TrackItem::ObjectPayload {
            data_stream_id: S,
            payload: text.clone(),
        };
        [begin, payload]
    });
    objects.collect()
}

impl Net {
    /// `true`: all is written. Otherwise, the publisher has to wait.
    #[track_caller]
    fn write_what_fits(
        &mut self,
        link: usize,
        request_id: RequestId,
        items: &mut VecDeque<TrackItem>,
    ) -> bool {
        while let Some(item) = items.front() {
            match self.try_write(link, request_id, item.clone()) {
                Ok(()) => drop(items.pop_front()),
                Err(Error::MoQPublishError(MoQPublishError::TooFarBehind)) => return false,
                Err(error) => panic!("{error:?}"),
            }
        }
        true
    }
}

/// The publisher of a FETCH has to wait, and nothing is lost.
#[rstest]
fn a_slow_fetch_holds_up_its_publisher(#[values(Draft18, Draft22)] version: Version) {
    let settings = RelaySettings {
        max_fetch_bytes: 50_000,
        ..RelaySettings::default()
    };
    let mut net = Net::with(settings);
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(version);
    net.stall(subscriber, true);
    let one = net.request(subscriber, fetch("a/t", LocationFilter::None));
    let (id, _) = net.incoming_fetch(publisher);
    net.send(publisher, id, M::FetchOk(FetchOk::new(at(99, 0), false)));
    net.write(publisher, id, begin_fetch());
    let mut items = long_objects(0..100, net.now);
    let is_done = net.write_what_fits(publisher, id, &mut items);
    assert!(!is_done, "nothing holds it up");
    assert!(waiting_bytes(&net.relay) < 70_000);
    net.stall(subscriber, false);
    while !net.write_what_fits(publisher, id, &mut items) {}
    net.write(publisher, id, end_of_fetch());
    let data = net.links[subscriber].data.iter();
    let sizes = data.filter_map(|data| match &data.item {
        TrackItem::ObjectPayload { payload, .. } => Some(payload.len()),
        _ => None,
    });
    assert_eq!(sizes.sum::<usize>(), 100 * 5_000);
    let received = net.received(subscriber, one);
    assert!(received[0].ends_with(" end"));
    let objects = received[0].split(' ').filter(|text| text.contains(".0="));
    assert_eq!(objects.count(), 100);
    net.finish();
}

// ---------------------------------------------------------------------------
// Data that comes before the answer to its request. Each request has a stream of its own, and so
// has its data, so this can happen at any time.

/// What needs a FETCH to the publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Only the publisher knows how much there is.
    Everything,
    /// The relay knows it from its subscription.
    Range,
    Fill,
}

/// Up to `max_fetch_bytes` of this, the publisher does not have to wait.
const FEW: u64 = 2;
const TOO_MANY: u64 = 20;

/// Two publishers of a track, and a subscriber that wants groups 0 to 99. The FETCH is at the
/// publisher that comes first here.
struct EarlyData {
    net: Net,
    publishers: [usize; 2],
    subscriber: usize,
    /// Of the subscriber.
    request: RequestId,
    /// At the publisher.
    fetch: RequestId,
}

impl EarlyData {
    fn new(version: Version, wanted: Wanted, timeout: Option<Duration>) -> Self {
        let settings = RelaySettings {
            max_fetch_bytes: 50_000,
            ..RelaySettings::default()
        };
        let mut net = Net::with(settings);
        let second = net.publisher(version, "a");
        let first = net.publisher(version, "a");
        let subscriber = net.connect(version);
        let filter = objects(at(0, 0), at(99, 0));
        if wanted != Wanted::Everything {
            net.request(subscriber, M::Subscribe(subscribe("a/t")));
            let (track, _) = net.incoming_subscribe(first);
            net.send(first, track, subscribe_ok(Some(at(99, 0))));
            net.messages(subscriber);
        }
        let (subscriber, request) = if wanted == Wanted::Fill {
            let mut fill = FillParameters::default();
            fill.filter = Some(filter);
            fill.fill_timeout = timeout;
            let mut request = subscribe("a/t");
            request.params.fill = Some(fill);
            // One session has a track only once.
            let link = net.connect(Draft22);
            (link, net.request(link, M::Subscribe(request)))
        } else {
            let mut request = Fetch::new(name("a/t"));
            request.params.filter = Some(filter);
            request.params.fill_timeout = timeout;
            (subscriber, net.request(subscriber, M::Fetch(request)))
        };
        let (fetch, _) = net.incoming_fetch(first);
        Self {
            net,
            publishers: [first, second],
            subscriber,
            request,
            fetch,
        }
    }

    /// The answer is on its way, and the data is faster. Returns what the publisher still has.
    fn write_early(&mut self, objects: u64) -> VecDeque<TrackItem> {
        let (net, publisher) = (&mut self.net, self.publishers[0]);
        net.delay_answers(publisher, true);
        let ok = M::FetchOk(FetchOk::new(at(99, 0), false));
        net.send(publisher, self.fetch, ok);
        net.write(publisher, self.fetch, begin_fetch());
        let mut early = long_objects(0..objects, net.now);
        net.write_what_fits(publisher, self.fetch, &mut early);
        early.extend(long_objects(objects..100, net.now));
        early
    }

    /// Writes the rest, however often the publisher has to wait.
    #[track_caller]
    fn write_rest(&mut self, publisher: usize, fetch: RequestId, mut rest: VecDeque<TrackItem>) {
        let before = rest.len();
        let is_done = self.net.write_what_fits(publisher, fetch, &mut rest);
        assert!(is_done, "{} of {before} items are left", rest.len());
        self.net.write(publisher, fetch, end_of_fetch());
    }

    /// This publisher gets a FETCH now, for at least all from this group on, and has all.
    #[track_caller]
    fn serve_from(&mut self, publisher: usize, group: u64) {
        let (fetch, request) = self.net.incoming_fetch(publisher);
        let start = match request.params.filter {
            Some(
                LocationFilter::AbsoluteStart(start)
                | LocationFilter::AbsoluteStartGroupEnd { start, .. }
                | LocationFilter::AbsoluteRange { start, .. },
            ) => start,
            other => panic!("{other:?}"),
        };
        // Each group has only its object 0.
        let first = start.group + u64::from(start.object > 0);
        assert!(first >= group && (first == 0) == (group == 0), "{start:?}");
        let ok = M::FetchOk(FetchOk::new(at(99, 0), false));
        self.net.send(publisher, fetch, ok);
        self.net.write(publisher, fetch, begin_fetch());
        let rest = long_objects(first..100, self.net.now);
        self.write_rest(publisher, fetch, rest);
    }

    /// The publisher has had its time. What it has sent is there, and the rest is unknown.
    #[track_caller]
    fn check_late_end(mut self, min_objects: usize) {
        let result = self
            .net
            .try_write(self.publishers[0], self.fetch, end_of_fetch());
        assert!(result.is_err(), "nobody has told the publisher");
        let groups = self.groups();
        assert!(groups.len() >= min_objects, "{groups:?}");
        assert!(groups.iter().copied().eq(0..groups.len() as u64));
        let received = self.net.received(self.subscriber, self.request);
        let end = received[0].rsplit(' ').nth(1).unwrap();
        assert!(end == "late-99.0" || end == "unknown-99.0", "{received:?}");
        self.finish();
    }

    /// The groups of all objects that have come.
    fn groups(&self) -> Vec<u64> {
        let data = self.net.links[self.subscriber].data.iter();
        let of_request = data.filter(|data| data.request_id == self.request);
        let groups = of_request.filter_map(|data| match &data.item {
            TrackItem::BeginObject { header, .. } => Some(header.group),
            _ => None,
        });
        groups.collect()
    }

    #[track_caller]
    fn finish(self) {
        assert_eq!(waiting_bytes(&self.net.relay), 0);
        self.net.finish();
    }
}

/// The subscriber reads all the time, so the publisher does not have to wait for long.
#[rstest]
fn a_fetch_goes_on_when_its_data_came_before_its_answer(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Wanted::Everything, Wanted::Range, Wanted::Fill)] wanted: Wanted,
    #[values(0, FEW, TOO_MANY)] early: u64,
) {
    let mut test = EarlyData::new(version, wanted, None);
    let rest = test.write_early(early);
    let publisher = test.publishers[0];
    test.net.delay_answers(publisher, false);
    assert_eq!(waiting_bytes(&test.net.relay), 0);
    test.write_rest(publisher, test.fetch, rest);
    assert!(test.groups().into_iter().eq(0..100));
    test.finish();
}

/// What the first publisher has sent does not count against the second one.
#[rstest]
fn another_publisher_takes_over_after_early_data(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Wanted::Everything, Wanted::Range, Wanted::Fill)] wanted: Wanted,
    #[values(FEW, TOO_MANY)] early: u64,
) {
    let mut test = EarlyData::new(version, wanted, None);
    test.write_early(early);
    // The answer does not come, but an error instead.
    test.net.cancel(test.publishers[0], test.fetch);
    // Nobody knows yet what the early data was good for. Otherwise, it stays.
    let first_group = match wanted {
        Wanted::Everything => 0,
        Wanted::Range | Wanted::Fill => FEW,
    };
    test.serve_from(test.publishers[1], first_group);
    assert!(test.groups().into_iter().eq(0..100), "{:?}", test.groups());
    test.finish();
}

/// The first publisher breaks off in the middle of an object. The subscriber knows nothing of it
/// yet, so nothing has to be reset.
#[rstest]
fn an_object_that_breaks_off_before_the_answer_comes_again(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] has_another: bool,
) {
    let mut test = EarlyData::new(version, Wanted::Range, None);
    let mut rest = test.write_early(FEW);
    let [first, second] = test.publishers;
    if !has_another {
        test.net.disconnect(second);
    }
    let begin = rest.pop_front().unwrap();
    test.net.write(first, test.fetch, begin);
    test.net.cancel(first, test.fetch);
    if has_another {
        test.serve_from(second, FEW);
        assert!(test.groups().into_iter().eq(0..100));
    } else {
        let (request, answer) = test.net.message(test.subscriber);
        assert_eq!(request, test.request);
        assert!(matches!(answer, M::RequestError(_)), "{answer:?}");
        assert!(test.groups().is_empty());
    }
    test.finish();
}

/// The answer never comes, but what is there goes to the subscriber when the time is over.
#[rstest]
fn early_data_arrives_when_the_answer_does_not(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Wanted::Range, Wanted::Fill)] wanted: Wanted,
    #[values(FEW, TOO_MANY)] early: u64,
) {
    let mut test = EarlyData::new(version, wanted, Some(ms(100)));
    test.write_early(early);
    test.net.wait(ms(100));
    test.check_late_end(FEW as usize);
}

/// The time is over in the middle of an object, which may be too large to wait for the answer as a
/// whole. It still arrives.
#[rstest]
fn an_early_object_is_not_cut_off(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Wanted::Range, Wanted::Fill)] wanted: Wanted,
    #[values(1_000, 60_000)] size: usize,
) {
    let mut test = EarlyData::new(version, wanted, Some(ms(100)));
    test.write_early(0);
    let (publisher, fetch) = (test.publishers[0], test.fetch);
    let begin = TrackItem::BeginObject {
        data_stream_id: S,
        header: ObjectHeader::new(0, 0),
        length: size as u64,
        at: test.net.now,
    };
    let payload = |len: usize| TrackItem::ObjectPayload {
        data_stream_id: S,
        payload: vec![0; len].into(),
    };
    test.net.write(publisher, fetch, begin);
    test.net.write(publisher, fetch, payload(size - 100));
    test.net.wait(ms(100));
    test.net.write(publisher, fetch, payload(100));
    let data = test.net.links[test.subscriber].data.iter();
    let sizes = data.map(|data| match &data.item {
        TrackItem::ObjectPayload { payload, .. } => payload.len(),
        _ => 0,
    });
    assert_eq!(sizes.sum::<usize>(), size);
    test.check_late_end(1);
}

fn begin_group(data_stream_id: DataStreamId, group: u64) -> TrackItem {
    TrackItem::BeginSubgroup {
        data_stream_id,
        group,
        subgroup: SubgroupIdFormat::Zero,
        priority: None,
        options: BeginSubgroupOptions::default(),
    }
}

/// A relay without sessions around it: for what no session would pass on, and for the moment
/// between two steps.
struct Alone {
    relay: MoQRelay,
    now: Instant,
    /// How the subscriptions of session 0 have ended.
    done: Vec<PublishDoneStatusCode>,
}

impl Alone {
    /// Session 0 wants something, and the others publish the same namespace.
    fn new(publishers: u64) -> Self {
        let settings = RelaySettings {
            max_fetch_bytes: 50_000,
            ..RelaySettings::default()
        };
        let now = Instant::now();
        let relay = MoQRelay::new(now, settings);
        let done = Vec::new();
        let mut alone = Self { relay, now, done };
        alone.relay.add_session();
        for session in 1..=publishers {
            assert_eq!(alone.relay.add_session(), SessionId(session));
            let request = PublishNamespace::new(namespace("a"));
            alone.says(session, RequestId::Peer(0), M::PublishNamespace(request));
        }
        alone.messages();
        alone
    }

    fn says(&mut self, session: u64, request_id: RequestId, message: M) {
        let event = Event::Control {
            request_id,
            message,
        };
        let event = SessionMessage::new(SessionId(session), event);
        self.relay
            .handle_event(Timed::new(self.now, event))
            .unwrap();
    }

    fn sends(&mut self, session: u64, request_id: RequestId, item: TrackItem) {
        let data = SessionMessage::new(SessionId(session), TrackData::new(request_id, item));
        self.relay.handle_read(Timed::new(self.now, data)).unwrap();
    }

    fn commands(&mut self) -> Vec<(u64, Command)> {
        let mut commands = Vec::new();
        while let Some((session_id, action)) = self.relay.poll_action() {
            match action {
                RelayAction::Command(command) => commands.push((session_id.0, command)),
                RelayAction::Data(data) => {
                    if let TrackItem::PublishDone(done) = data.item {
                        self.done.push(done.status_code);
                    }
                }
            }
        }
        commands
    }

    /// The last publisher has a subscription that starts again, and its data comes before its
    /// answer. Returns its request, the update of the subscriber, and the one for the publisher,
    /// which has gone to nobody yet.
    fn resuming(&mut self) -> (RequestId, RequestId, RelayAction) {
        let (one, update) = (RequestId::Peer(0), RequestId::Peer(2));
        self.says(0, one, M::Subscribe(paused("a/t")));
        let (publisher, track, _) = self.message();
        self.says(publisher, track, subscribe_ok(None));
        assert!(matches!(self.message(), (0, _, M::SubscribeOk(_))));
        let resume = M::RequestUpdate(RequestUpdate::new(one, forward(true)));
        self.says(0, update, resume);
        let (session_id, action) = self.relay.poll_action().unwrap();
        assert_eq!(session_id, SessionId(publisher));
        for item in [begin_group(S, 0), begin_group(DataStreamId::new(1001), 1)] {
            self.sends(publisher, track, item);
        }
        (track, update, action)
    }

    fn messages(&mut self) -> Vec<(u64, RequestId, M)> {
        let commands = self.commands().into_iter();
        let messages = commands.filter_map(|(session, command)| match command {
            Command::Control {
                request_id,
                message,
            } => Some((session, request_id, message)),
            _ => None,
        });
        messages.collect()
    }

    /// The only message.
    #[track_caller]
    fn message(&mut self) -> (u64, RequestId, M) {
        let messages = self.messages();
        let [message] = &messages[..] else {
            panic!("{messages:?}");
        };
        message.clone()
    }
}

/// The publisher has to wait because of data that is not for the subscriber, as its answer shows.
/// It may go on then, or it is not needed any more.
#[rstest]
#[case::there_is_more(at(99, 0))]
#[case::there_is_nothing(at(2, 0))]
fn early_data_for_nobody_does_not_hold_up_its_publisher(#[case] end: AbsoluteLocation) {
    let mut alone = Alone::new(1);
    let filter = LocationFilter::AbsoluteStart(at(50, 0));
    alone.says(0, RequestId::Peer(0), fetch("a/t", filter));
    let (1, id, M::Fetch(_)) = alone.message() else {
        panic!("no FETCH");
    };
    alone.sends(1, id, begin_fetch());
    for item in long_objects(0..12, alone.now) {
        alone.sends(1, id, item);
    }
    let flow = |state| Command::FlowControl {
        request_id: id,
        state,
    };
    assert_eq!(alone.commands(), [(1, flow(FlowControlState::Blocked))]);
    assert!(waiting_bytes(&alone.relay) > 50_000);
    alone.says(1, id, M::FetchOk(FetchOk::new(end, false)));
    assert_eq!(waiting_bytes(&alone.relay), 0);
    let commands = alone.commands();
    let of_publisher = commands.iter().filter(|(session, _)| *session == 1);
    let of_publisher: Vec<_> = of_publisher.map(|(_, command)| command).collect();
    let code = Some(ResetStreamErrorCode::CANCELLED);
    let expected = match end.group {
        99 => flow(FlowControlState::Unblocked),
        _ => Command::Cancel {
            request_id: id,
            code,
        },
    };
    assert_eq!(of_publisher, [&expected]);
}

/// The session of the publisher refuses the update that starts the track again, and data waits for
/// its answer. The publisher never hears of it, so there is no PUBLISH_DONE either.
#[rstest]
fn an_update_that_the_session_refuses_ends_the_subscription(
    #[values(false, true)] has_another: bool,
) {
    let mut alone = Alone::new(if has_another { 2 } else { 1 });
    let (track, update, command) = alone.resuming();
    let publisher = if has_another { 2 } else { 1 };
    assert!(waiting_bytes(&alone.relay) > 0);
    let too_far_behind = Error::MoQPublishError(MoQPublishError::TooFarBehind);
    alone
        .relay
        .action_failed(SessionId(publisher), command, too_far_behind);
    assert_eq!(waiting_bytes(&alone.relay), 0);
    let commands = alone.commands();
    let code = Some(ResetStreamErrorCode::CANCELLED);
    let cancel = Command::Cancel {
        request_id: track,
        code,
    };
    assert_eq!(commands[0], (publisher, cancel));
    if has_another {
        // The subscriber has its answer when the other one does.
        let [
            (
                1,
                Command::Control {
                    request_id,
                    message: M::Subscribe(request),
                },
            ),
        ] = &commands[1..]
        else {
            panic!("{commands:?}");
        };
        assert_ne!(request.params.forward, Some(false));
        alone.says(1, *request_id, subscribe_ok(Some(at(4, 0))));
        let (0, id, M::RequestUpdateOk(ok)) = alone.message() else {
            panic!("no answer");
        };
        assert_eq!((id, ok.largest), (update, Some(at(4, 0))));
    } else {
        let ok = M::RequestUpdateOk(RequestUpdateOk::default());
        let answer = Command::Control {
            request_id: update,
            message: ok,
        };
        assert_eq!(commands[1..], [(0, answer)]);
        assert_eq!(alone.done, [PublishDoneStatusCode::INTERNAL_ERROR]);
    }
    // What still comes from there is for nobody.
    alone.sends(publisher, track, begin_group(S, 1));
    assert!(alone.commands().is_empty());
    assert_eq!(waiting_bytes(&alone.relay), 0);
}

/// The publisher has ended the track, and the session knows that already. So nothing is wrong, and
/// nobody cancels what is still to come.
#[test]
fn an_update_that_comes_too_late_changes_nothing() {
    let mut alone = Alone::new(2);
    let (track, _, command) = alone.resuming();
    alone
        .relay
        .action_failed(SessionId(2), command, Error::UnknownId);
    assert!(alone.commands().is_empty());
    let done = PublishDone::new(TRACK_ENDED, "");
    alone.sends(2, track, TrackItem::PublishDone(done));
    assert!(matches!(alone.message(), (0, _, M::RequestUpdateOk(_))));
    assert_eq!(alone.done, [TRACK_ENDED]);
    assert_eq!(waiting_bytes(&alone.relay), 0);
}

/// What waits for the answer to an update has a limit of 64 KiB, whatever it is.
#[rstest]
#[case::datagrams(&[false])]
#[case::objects(&[true])]
#[case::both(&[false, true, true])]
fn held_data_keeps_to_its_limit(
    #[values(Draft18, Draft22)] version: Version,
    #[case] has_stream: &[bool],
) {
    const SIZE: usize = 1_000;
    let settings = RelaySettings::default()
        .with_forwarder(ForwarderSettings::default().with_max_datagrams(10_000));
    let mut net = Net::with(settings);
    let (publisher, track, subscriber, one) = net.pair(version, version);
    net.update(subscriber, one, forward(false));
    net.message(subscriber);
    net.incoming_update(publisher);
    net.update(subscriber, one, forward(true));
    let (resume, M::RequestUpdate(_)) = net.message(publisher) else {
        panic!("no update");
    };
    net.delay_answers(publisher, true);
    let ok = M::RequestUpdateOk(RequestUpdateOk::default());
    net.send(publisher, resume, ok);
    let text = "x".repeat(SIZE);
    let received = |net: &Net| {
        let items = net.links[subscriber].data.iter().map(|data| &data.item);
        let sizes = items.map(|item| match item {
            TrackItem::Datagram { payload, .. } | TrackItem::ObjectPayload { payload, .. } => {
                payload.len()
            }
            _ => 0,
        });
        sizes.sum::<usize>()
    };
    let mut most = 0;
    for (group, has_stream) in (0..300).zip(has_stream.iter().cycle()) {
        if *has_stream {
            net.group(publisher, track, group, &[&text]);
        } else {
            let datagram = TrackItem::Datagram {
                header: ObjectHeader::new(group, 0),
                payload: text.clone().into(),
                last_in_group: false,
                at: net.now,
            };
            net.write(publisher, track, datagram);
        }
        let held = (group as usize + 1) * SIZE - received(&net);
        let counted = waiting_bytes(&net.relay);
        assert!(held <= counted && counted <= 64 << 10, "{held} {counted}");
        most = most.max(held);
    }
    assert!(most > 32 << 10, "only {most}");
    assert_eq!(
        received(&net),
        300 * SIZE,
        "it has gone on without the answer"
    );
    net.delay_answers(publisher, false);
    assert_eq!(waiting_bytes(&net.relay), 0);
    net.finish();
}

// ---------------------------------------------------------------------------
// Range filters (7.4). The relay takes everything, and each session sends what its peer wants.

const LEVEL: u64 = 0x100;

fn ids(start: u64, end: u64) -> RangeFilter {
    RangeFilter::object_id(0, [start..=end]).unwrap()
}

fn level(level: u64) -> RangeFilter {
    RangeFilter::track_property(0, LEVEL, [level..=level]).unwrap()
}

fn with_filters(filters: &[RangeFilter]) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_range_filters(filters.to_vec())
}

impl Net {
    fn subscribe_filtered_tracks(&mut self, link: usize, filters: &[RangeFilter]) -> RequestId {
        let request = SubscribeTracks::new(namespace("a"))
            .with_params(SubscribeTracksParameters::default().with_range_filters(filters.to_vec()));
        self.request(link, M::SubscribeTracks(request))
    }

    #[track_caller]
    fn published_with_level(&mut self, link: usize, track: &str, value: u64) -> RequestId {
        let request = PublishRequest::new(name(track)).with_extensions(properties(LEVEL, value));
        self.published_as(link, request)
    }
}

/// The publisher need not know of filters, and one with filters takes nothing from the others.
#[rstest]
fn each_subscriber_has_its_own_filters(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let picky = net.connect(Draft22);
    let mut request = subscribe("a/t");
    request.params.range_filters = vec![ids(1, 2)];
    let one = net.request(picky, M::Subscribe(request));
    let (track, request) = net.incoming_subscribe(publisher);
    assert_eq!(request.params.range_filters, []);
    net.send(publisher, track, subscribe_ok(None));
    net.subscribe_ok(picky, one);
    let other = net.connect(version);
    let (two, _) = net.subscribed(other, subscribe("a/t"));
    net.group(publisher, track, 0, &["a", "b", "c", "d"]);
    // Nothing of this one is for the first one.
    net.group(publisher, track, 1, &["e"]);
    assert_eq!(net.received(picky, one), ["0: 1=b 2=c end"]);
    let all = ["0: 0=a 1=b 2=c 3=d end", "1: 0=e end"];
    assert_eq!(net.received(other, two), all);

    net.update(picky, one, with_filters(&[ids(0, 0)]));
    net.messages(picky);
    net.group(publisher, track, 2, &["f", "g"]);
    assert_eq!(net.received(picky, one)[1..], ["2: 0=f end"]);
    assert!(net.is_quiet(publisher));

    // The cache has everything, whoever has asked for it.
    let with_filters = |filters: &[RangeFilter]| {
        let request = Fetch::new(name("a/t")).with_params(
            FetchParameters::default()
                .with_filter(LocationFilter::None)
                .with_range_filters(filters.to_vec()),
        );
        M::Fetch(request)
    };
    let expected = "fetch: 0.1=b 0.2=c 2.1=g end";
    let three = net.request(picky, with_filters(&[ids(1, 2)]));
    assert_eq!(net.received(picky, three), [expected]);
    let four = net.request(other, with_filters(&[]));
    let expected = "fetch: 0.0=a 0.1=b 0.2=c 0.3=d 1.0=e 2.0=f 2.1=g end";
    assert_eq!(net.received(other, four), [expected]);
    assert!(net.is_quiet(publisher));
    net.end(publisher, track, TRACK_ENDED);
    assert_eq!(net.received(picky, one).last().unwrap(), "TRACK_ENDED");
    net.finish();
}

/// It fetches all, so that the next one can have it from the cache.
#[rstest]
fn a_fetch_with_filters_fills_the_cache(#[values(Draft18, Draft22)] version: Version) {
    let mut net = Net::new();
    let publisher = net.publisher(version, "a");
    let subscriber = net.connect(Draft22);
    let request = Fetch::new(name("a/t")).with_params(
        FetchParameters::default()
            .with_filter(objects(at(4, 0), at(4, 3)))
            .with_range_filters(vec![ids(1, 1)]),
    );
    let one = net.request(subscriber, M::Fetch(request));
    let (id, request) = net.incoming_fetch(publisher);
    assert_eq!(request.params.range_filters, []);
    let all = [(4, 0), (4, 1), (4, 2), (4, 3)];
    net.answer_fetch(publisher, id, at(4, 3), &all);
    assert_eq!(net.received(subscriber, one), ["fetch: 4.1=x end"]);
    let two = net.request(subscriber, fetch("a/t", objects(at(4, 0), at(4, 3))));
    let expected = ["fetch: 4.0=x 4.1=x 4.2=x 4.3=x end"];
    assert_eq!(net.received(subscriber, two), expected);
    assert!(net.is_quiet(publisher));
    net.finish();
}

#[test]
fn a_fill_has_the_filters_of_its_subscription() {
    let mut net = Net::new();
    let (publisher, track, _, _) = net.pair(Draft22, Draft22);
    net.group(publisher, track, 0, &["a", "b", "c"]);
    let subscriber = net.connect(Draft22);
    let mut request = subscribe("a/t");
    request.params.range_filters = vec![ids(1, 1)];
    let fill = FillParameters::default().with_filter(LocationFilter::None);
    request.params.fill = Some(fill);
    let one = net.request(subscriber, M::Subscribe(request));
    net.group(publisher, track, 1, &["d", "e", "f"]);
    let received = net.received(subscriber, one);
    assert_eq!(received, ["fill: 0.1=b end", "1: 1=e end"]);
    net.finish();
}

/// It is about the properties of the track, whether the subscriber gets to see them or not.
#[rstest]
fn only_tracks_that_pass_are_offered(
    #[values(Draft18, Draft22)] version: Version,
    #[values(None, Some(false))] include_properties: Option<bool>,
) {
    let mut net = Net::new();
    let publisher = net.connect(version);
    let subscriber = net.connect(Draft22);
    let is_there = net.published_with_level(publisher, "a/early", 1);
    // Nobody wants it, and that stays so.
    net.published_with_level(publisher, "a/other", 2);
    let mut request = SubscribeTracks::new(namespace("a"));
    request.params.range_filters = vec![level(1), ids(1, 1)];
    request.params.include_properties = include_properties;
    net.request(subscriber, M::SubscribeTracks(request));
    assert_eq!(net.incoming_update(publisher).params, forward(true));
    assert!(net.is_quiet(publisher));
    let (one, publish) = net.incoming_publish(subscriber);
    assert_eq!(publish.full_track_name, name("a/early"));
    let expected = match include_properties {
        None => properties(LEVEL, 1),
        Some(_) => Extensions::new(),
    };
    assert_eq!(publish.extensions, expected);
    net.send(subscriber, one, M::PublishOk(PublishOk::default()));
    net.group(publisher, is_there, 0, &["a", "b", "c"]);
    assert_eq!(net.received(subscriber, one), ["0: 1=b end"]);

    net.published_with_level(publisher, "a/late", 3);
    net.published(publisher, "a/plain");
    assert!(net.is_quiet(subscriber), "not even a PUBLISH_SKIPPED");
    net.published_with_level(publisher, "a/late too", 1);
    let (_, publish) = net.incoming_publish(subscriber);
    assert_eq!(publish.full_track_name, name("a/late too"));
    net.finish();
}

/// What was there stays (9.5.2), and only tracks that did not pass before are new.
#[test]
fn an_update_of_the_filters_for_tracks() {
    let mut net = Net::new();
    let publisher = net.connect(Draft22);
    let subscriber = net.connect(Draft22);
    let tracks = net.subscribe_filtered_tracks(subscriber, &[level(1)]);
    net.messages(subscriber);
    let one = net.published_with_level(publisher, "a/one", 1);
    let (first, _) = net.incoming_publish(subscriber);
    net.send(subscriber, first, M::PublishOk(PublishOk::default()));
    net.published_with_level(publisher, "a/two", 2);
    assert!(net.is_quiet(subscriber));

    net.update(subscriber, tracks, with_filters(&[level(2)]));
    net.answer_updates(publisher);
    let (second, publish) = net.incoming_publish(subscriber);
    assert_eq!(publish.full_track_name, name("a/two"));
    let error = RequestError::new(RequestErrorCode::UNINTERESTED, "no");
    net.send(subscriber, second, M::RequestError(error));
    net.group(publisher, one, 0, &["a"]);
    assert_eq!(net.received(subscriber, first), ["0: 0=a end"]);

    // Without filters, everything passes. It has declined the second one.
    net.answer_updates(publisher);
    net.published(publisher, "a/plain");
    let remove = RangeFilter::remove(RangeFilterType::TrackProperty);
    net.update(subscriber, tracks, with_filters(&[remove]));
    net.answer_updates(publisher);
    let (_, publish) = net.incoming_publish(subscriber);
    assert_eq!(publish.full_track_name, name("a/plain"));
    net.finish();
}

/// 7.5: all subscribers together cannot make the relay compare for ever.
#[test]
fn there_are_not_too_many_filters_for_tracks() {
    let settings = RelaySettings::default().with_max_tracks_filter_ranges(3);
    let mut net = Net::with(settings);
    let is_ok = |message: &M| matches!(message, M::SubscribeTracksOk(_));
    let two = [level(1), ids(0, 1)];
    let first = net.connect(Draft22);
    let one = net.subscribe_filtered_tracks(first, &two);
    assert!(net.take(first, one, is_ok).is_some());
    let second = net.connect(Draft22);
    net.subscribe_filtered_tracks(second, &two);
    assert_eq!(net.error(second), RequestErrorCode::CONFLICTING_FILTERS);
    // Those without filters cost nothing, and one more range is fine.
    for filters in [&[][..], &two[..1]] {
        let link = net.connect(Draft22);
        let id = net.subscribe_filtered_tracks(link, filters);
        assert!(net.take(link, id, is_ok).is_some());
    }
    // An update counts instead of what was there.
    let is_ok = |message: &M| matches!(message, M::RequestUpdateOk(_));
    let same = net.update(first, one, with_filters(&[level(5)]));
    assert!(net.take(first, same, is_ok).is_some());
    let more = [RangeFilter::track_property(0, LEVEL, [1..=1, 3..=3]).unwrap()];
    net.update(first, one, with_filters(&more));
    assert_eq!(net.error(first), RequestErrorCode::CONFLICTING_FILTERS);
    // Its request has ended with that, so there is room again.
    let id = net.subscribe_filtered_tracks(second, &two);
    let is_ok = |message: &M| matches!(message, M::SubscribeTracksOk(_));
    assert!(net.take(second, id, is_ok).is_some());
    net.finish();
}

/// Whoever asks for data first gets nothing until the commands are out, so the answer to a request
/// is always there before its data.
#[test]
fn no_data_overtakes_a_command() {
    let mut alone = Alone::new(1);
    let request = PublishRequest::new(name("a/t"));
    alone.says(1, RequestId::Peer(2), M::Publish(request));
    alone.messages();
    alone.sends(1, RequestId::Peer(2), begin_group(S, 0));
    for mut item in long_objects(0..1, alone.now) {
        if let TrackItem::BeginObject { header, .. } = &mut item {
            header.subgroup = Some(0);
        }
        alone.sends(1, RequestId::Peer(2), item);
    }
    let (start, end) = (at(0, 0), at(0, 0));
    let filter = LocationFilter::AbsoluteRange { start, end };
    alone.says(0, RequestId::Peer(0), fetch("a/t", filter));
    assert_eq!(alone.relay.poll_write(), None);
    let answer = alone.relay.poll_event().unwrap().message;
    let Command::Control { message, .. } = answer.message else {
        panic!("{answer:?}");
    };
    assert!(matches!(message, M::FetchOk(_)), "{message:?}");
    let data = alone.relay.poll_write().unwrap().message.message;
    assert!(matches!(data.item, TrackItem::BeginFetch { .. }));
}

/// A kind of data that waits in the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Subgroup,
    Datagram,
    Held,
    Fetch,
}

impl Alone {
    /// Something of this kind waits, and nothing else. Returns how many bytes that are.
    fn with_waiting(kind: Kind) -> (Self, usize) {
        let mut alone = Self::new(1);
        let now = alone.now;
        let mut bytes = 0;
        if kind == Kind::Held {
            // There are two streams without objects.
            let (track, _, _) = alone.resuming();
            bytes = 2 * begin_group(S, 0).buffered_size();
            assert_eq!(alone.relay.backlog().held_bytes, bytes, "{track:?}");
            return (alone, bytes);
        }
        let filter = LocationFilter::AbsoluteStart(at(0, 0));
        let request = match kind {
            Kind::Fetch => fetch("a/t", filter),
            _ => M::Subscribe(subscribe("a/t")),
        };
        alone.says(0, RequestId::Peer(0), request);
        let (_, track, _) = alone.message();
        let mut items = Vec::new();
        match kind {
            Kind::Subgroup => {
                alone.says(1, track, subscribe_ok(None));
                let header = ObjectHeader::new(0, 0).with_subgroup(0);
                alone.sends(1, track, begin_group(S, 0));
                items.push(TrackItem::BeginObject {
                    data_stream_id: S,
                    header,
                    length: 5,
                    at: now,
                });
            }
            Kind::Datagram => {
                alone.says(1, track, subscribe_ok(None));
                items.push(TrackItem::Datagram {
                    header: ObjectHeader::new(0, 0),
                    payload: "abcde".into(),
                    last_in_group: false,
                    at: now,
                });
            }
            _ => {
                alone.sends(1, track, begin_fetch());
                let ok = FetchOk::new(at(9, 9), false);
                alone.says(1, track, M::FetchOk(ok));
                items.extend(long_objects(0..1, now));
            }
        }
        for item in items {
            bytes += item.buffered_size();
            alone.sends(1, track, item);
        }
        (alone, bytes)
    }
}

/// Whatever waits is in the backlog, where it belongs, and is gone with its subscriber.
#[rstest]
fn everything_that_waits_is_in_the_backlog(
    #[values(Kind::Subgroup, Kind::Datagram, Kind::Held, Kind::Fetch)] kind: Kind,
) {
    let (mut alone, bytes) = Alone::with_waiting(kind);
    let cache_bytes = alone.relay.cache().unwrap().cached_bytes();
    let backlog = alone.relay.backlog();
    let mut expected = RelayBacklog {
        cache_bytes,
        commands: backlog.commands,
        command_bytes: backlog.command_bytes,
        ..RelayBacklog::default()
    };
    // An answer goes before the data, or an update.
    assert_eq!(backlog.commands, usize::from(kind != Kind::Held));
    assert_eq!(backlog.command_bytes > 0, backlog.commands > 0);
    match kind {
        Kind::Subgroup => expected.subgroup_bytes = bytes,
        Kind::Datagram => (expected.datagrams, expected.datagram_bytes) = (1, bytes),
        Kind::Held => expected.held_bytes = bytes,
        Kind::Fetch => expected.fetch_bytes = bytes,
    }
    assert!(bytes > 0);
    assert_eq!(backlog, expected);
    alone.relay.remove_session(SessionId(0));
    alone.relay.remove_session(SessionId(1));
    expected = RelayBacklog {
        cache_bytes: alone.relay.cache().unwrap().cached_bytes(),
        ..RelayBacklog::default()
    };
    assert_eq!(alone.relay.backlog(), expected);
}

fn datagram(group: u64, at: Instant) -> TrackItem {
    TrackItem::Datagram {
        header: ObjectHeader::new(group, 0),
        payload: "abcde".into(),
        last_in_group: false,
        at,
    }
}

/// Each event here is for many sessions, and the host does not do all that follows from it at once. So
/// it takes no more events while many commands wait. Nothing piles up then, and the objects of others
/// come in time.
#[test]
fn many_commands_do_not_pile_up() {
    const WATCHERS: u64 = 32;
    const MAX_COMMANDS: usize = 200;
    let mut alone = Alone::new(1);
    let (subscription, now) = (RequestId::Peer(0), alone.now);
    alone.says(0, subscription, M::Subscribe(subscribe("a/t")));
    let (publisher, track, _) = alone.message();
    alone.says(publisher, track, subscribe_ok(None));
    for _ in 0..WATCHERS {
        let watcher = alone.relay.add_session().0;
        let prefix = || namespace("b");
        let request = SubscribeNamespace::new(prefix());
        alone.says(watcher, RequestId::Peer(0), M::SubscribeNamespace(request));
        let request = SubscribeTracks::new(prefix());
        alone.says(watcher, RequestId::Peer(2), M::SubscribeTracks(request));
    }
    let busy = alone.relay.add_session().0;
    alone.messages();

    let (mut next, mut most, mut arrived) = (0, 0, 0);
    for round in 0..200 {
        let mut taken = 0;
        while taken < 64 && alone.relay.num_commands() < MAX_COMMANDS {
            // A namespace and a track, which are gone at once.
            let (request_id, is_over) = (RequestId::Peer(next / 2), next % 2 == 1);
            let name = name(&format!("b/{}/t", next / 4));
            (next, taken) = (next + 1, taken + 1);
            if is_over {
                let code = Some(ResetStreamErrorCode::CANCELLED);
                let event = Event::Cancel { request_id, code };
                let event = SessionMessage::new(SessionId(busy), event);
                alone.relay.handle_event(Timed::new(now, event)).unwrap();
            } else if next % 4 == 3 {
                let request = PublishNamespace::new(name.track_namespace);
                alone.says(busy, request_id, M::PublishNamespace(request));
            } else {
                alone.says(busy, request_id, M::Publish(PublishRequest::new(name)));
            }
        }
        alone.sends(publisher, track, datagram(round, now));
        let backlog = alone.relay.backlog();
        assert_eq!(backlog.commands, alone.relay.num_commands());
        most = most.max(backlog.commands);
        let _ = alone.relay.flush(now, 100, |session_id, action| {
            let is_data = matches!(action.message, RelayAction::Data(_));
            arrived += u64::from(session_id == SessionId(0) && is_data);
            Ok(())
        });
        // The other sessions may have a turn first, with what waits for them.
        assert!(round < arrived + 10, "only {arrived} in round {round}");
    }
    assert!(next > 300, "the publisher has its turns too: {next}");
    // One event more, for everybody: an offer, and its end.
    let limit = MAX_COMMANDS + 2 * WATCHERS as usize;
    assert!((MAX_COMMANDS..=limit).contains(&most), "{most}");
    while alone.relay.flush(now, 100, |_, _| Ok(())) {}
    let backlog = alone.relay.backlog();
    assert_eq!((backlog.commands, backlog.command_bytes), (0, 0));
    assert_eq!(backlog.namespace_changes, 0);
}

/// It is the session with the objects itself that hears of very many namespaces. Each time there are
/// others, so there is always something to hear.
#[test]
fn news_do_not_hold_up_objects_of_the_same_session() {
    const NAMES: u64 = 500;
    let mut alone = Alone::new(1);
    let (subscription, now) = (RequestId::Peer(0), alone.now);
    alone.says(0, subscription, M::Subscribe(subscribe("a/t")));
    let (publisher, track, _) = alone.message();
    alone.says(publisher, track, subscribe_ok(None));
    let request = SubscribeNamespace::new(namespace("b"));
    alone.says(0, RequestId::Peer(2), M::SubscribeNamespace(request));
    let busy = alone.relay.add_session().0;
    alone.messages();
    for round in 0..10 {
        for name in NAMES * round..NAMES * (round + 1) {
            let request = PublishNamespace::new(namespace(&format!("b/{name}")));
            alone.says(
                busy,
                RequestId::Peer(2 * name),
                M::PublishNamespace(request),
            );
        }
        assert!(alone.relay.backlog().namespace_changes >= NAMES as usize);
        alone.sends(publisher, track, datagram(round, now));
        let mut has_come = false;
        // The other session may have a turn first, with its answers.
        let _ = alone.relay.flush(now, 70, |_, action| {
            has_come |= matches!(action.message, RelayAction::Data(_));
            Ok(())
        });
        assert!(has_come, "round {round}");
    }
}

/// A namespace that comes and goes before anybody has heard of it leaves nothing behind, however
/// little the host does.
#[test]
fn namespaces_that_come_and_go_do_not_pile_up() {
    let mut alone = Alone::new(0);
    for _ in 0..32 {
        let watcher = alone.relay.add_session().0;
        let request = SubscribeNamespace::new(namespace("a"));
        alone.says(watcher, RequestId::Peer(0), M::SubscribeNamespace(request));
    }
    alone.messages();
    for id in 0..1000 {
        let request_id = RequestId::Peer(2 * id);
        let request = PublishNamespace::new(namespace(&format!("a/{id}")));
        alone.says(0, request_id, M::PublishNamespace(request));
        assert_eq!(alone.relay.backlog().namespace_changes, 32);
        let event = Event::Cancel {
            request_id,
            code: None,
        };
        let event = SessionMessage::new(SessionId(0), event);
        let event = Timed::new(alone.now, event);
        alone.relay.handle_event(event).unwrap();
    }
    let backlog = alone.relay.backlog();
    // Its own answers.
    assert_eq!((backlog.commands, backlog.namespace_changes), (1000, 0));
    assert_eq!(alone.messages().len(), 1000);
}

/// What a session refuses waits in the relay, until the session has room.
#[test]
fn what_a_session_refuses_is_in_the_backlog() {
    let (mut alone, bytes) = Alone::with_waiting(Kind::Datagram);
    let too_far_behind = || Error::MoQPublishError(MoQPublishError::TooFarBehind);
    assert_eq!(alone.relay.backlog().datagram_bytes, bytes);
    alone.messages();
    assert_eq!(waiting_bytes(&alone.relay), 0);

    let (mut alone, _) = Alone::with_waiting(Kind::Subgroup);
    let action = std::iter::from_fn(|| alone.relay.poll_action());
    let begin = action.into_iter().find(|(_, action)| match action {
        RelayAction::Data(data) => matches!(data.item, TrackItem::BeginSubgroup { .. }),
        _ => false,
    });
    let (session_id, begin) = begin.unwrap();
    alone
        .relay
        .action_failed(session_id, begin.clone(), too_far_behind());
    let backlog = alone.relay.backlog();
    let size = begin_group(S, 0).buffered_size();
    assert_eq!((backlog.refused_items, backlog.refused_bytes), (1, size));
    assert_eq!(alone.relay.poll_action(), None);
    alone.relay.session_ready(session_id);
    assert_eq!(alone.relay.poll_action(), Some((session_id, begin)));
    assert_eq!(alone.relay.backlog().refused_items, 0);
}
