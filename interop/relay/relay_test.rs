//! `MoQTSession<Relay>` under a real relay, on `tokio`, with real sockets and the real clock. The
//! clients are sessions as any application has them.

// One range is not the numbers in it.
#![allow(clippy::single_range_in_vec_init)]

#[macro_use]
#[path = "../../moqt/tests/common/sockets.rs"]
mod sockets;
#[path = "../../moqt/tests/common/stock.rs"]
mod stock;

use std::collections::BTreeSet;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqr::{CacheSettings, ForwarderSettings, RelaySettings};
use moqt::proto::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use moqt::proto::filter::{LocationFilter, RangeFilter};
use moqt::proto::message::{
    ControlMessage, Fetch, Goaway, PublishDone, PublishNamespace, PublishOk, PublishRequest,
    RequestError, RequestUpdateOk, SubscribeNamespace, SubscribeOk, SubscribeRequest,
    SubscribeTracks, TrackStatus,
};
use moqt::proto::object::{
    BeginSubgroupOptions, ObjectHeader, ReceivedItem, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::{
    AuthToken, FetchParameters, RequestUpdateParameters, SubscribeParameters,
    SubscribeTracksParameters,
};
use moqt::proto::property::{PropertyValue, encode_properties};
use moqt::proto::settings::{BufferingThresholds, MoQSettings};
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::proto::{Event, Version};
use moqt::{
    Config, Error, MoQTSession, NamespaceEvent, PublishNamespaceHandle, Request, Runtime,
    SubscriptionHandle, TokioRuntime, TrackPublisher, Transport, mode,
};
use moqx::relay::Relay;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};

use Version::{Draft18, Draft22};

use sockets::{Certificate, Kind};
use stock::{Collector, Stock, collect, from_the_past};

const LIMIT: Duration = Duration::from_secs(20);
const SECOND: Duration = Duration::from_secs(1);

fn runtime() -> Arc<dyn Runtime> {
    Arc::new(TokioRuntime)
}

fn full_track_name(name: &'static str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), name)
}

fn live() -> TrackNamespace {
    TrackNamespace::new(["live"])
}

/// A relay that listens.
struct Net {
    relay: Relay,
    certificate: Certificate,
    server: Arc<dyn Transport>,
    client: Kind,
    /// One for each session, in the order of their connections.
    tasks: Arc<Mutex<Vec<AbortHandle>>>,
}

impl Net {
    fn new(client: Kind, server: Kind) -> Self {
        Self::with(client, server, RelaySettings::default(), Config::default())
    }

    fn with(client: Kind, server: Kind, settings: RelaySettings, config: Config) -> Self {
        Self::with_relay(client, server, Relay::new(runtime(), settings), config)
    }

    fn with_relay(client: Kind, server: Kind, relay: Relay, config: Config) -> Self {
        let certificate = Certificate::new();
        let server = certificate.server(server, runtime());
        let (transport, everybody) = (server.clone(), relay.clone());
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let running = tasks.clone();
        tokio::spawn(async move {
            while let Some(connection) = poll_fn(|cx| transport.poll_accept(cx)).await {
                let (relay, config) = (everybody.clone(), config.clone());
                let task = tokio::spawn(async move {
                    let session = MoQTSession::accept(runtime(), connection, config).await?;
                    relay.run(session).await
                });
                running.lock().unwrap().push(task.abort_handle());
            }
        });
        Self {
            relay,
            certificate,
            server,
            client,
            tasks,
        }
    }

    async fn connect(&self, version: Version) -> MoQTSession {
        self.connect_with(version, Config::default()).await
    }

    async fn connect_with(&self, version: Version, config: Config) -> MoQTSession {
        let client = self.certificate.client(self.client, runtime(), version);
        let addr = self.server.local_addr().unwrap();
        let uri = format!("moqt://{addr}");
        let session = MoQTSession::connect(runtime(), &*client, addr, &uri, config).await;
        let session = session.unwrap();
        assert_eq!(session.version(), version);
        session
    }

    /// Of everything in the relay but its cache.
    fn waiting_bytes(&self) -> usize {
        let backlog = self.relay.with(|relay| relay.backlog());
        backlog.subgroup_bytes
            + backlog.datagram_bytes
            + backlog.refused_bytes
            + backlog.held_bytes
            + backlog.fetch_bytes
    }

    /// What waits for subscribers that are behind. This is what the forwarder limits. Beyond that,
    /// each open stream may have an item that its session has refused: many on a slow computer.
    fn subgroup_bytes(&self) -> usize {
        self.relay.with(|relay| relay.backlog()).subgroup_bytes
    }

    /// Everybody has gone, and then the relay keeps nothing but its cache.
    async fn finish(self) {
        self.server.close();
        while self.relay.with(|relay| relay.num_tracks()) > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(self.waiting_bytes(), 0);
    }
}

async fn publish_live(session: &MoQTSession) -> PublishNamespaceHandle {
    let request = PublishNamespace::new(live());
    session.publish_namespace(request).await.unwrap()
}

/// With each version for the publisher.
async fn with_versions(test: impl AsyncFn(Version)) {
    with_versions_within(LIMIT, test).await;
}

async fn with_versions_within(limit: Duration, test: impl AsyncFn(Version)) {
    for version in [Draft18, Draft22] {
        let test = timeout(limit, test(version));
        test.await.expect("this takes too long");
    }
}

on_all_transports! {
    late_subscribers_miss_nothing,
    old_objects_come_from_the_cache_or_the_publisher,
    a_track_that_is_offered,
    each_subscriber_gets_what_passes_its_filters,
    only_tracks_that_pass_are_offered,
    a_slow_subscriber_does_not_delay_the_others,
    a_stalled_subscriber_costs_the_others_nothing,
    namespaces_that_come_and_go_cost_the_others_nothing,
    a_subscriber_waits_for_its_publisher,
    a_publisher_that_goes_away,
    a_session_whose_task_is_aborted,
    everybody_hears_a_goaway,
    the_program_says_who_may_do_what,
    a_client_that_is_turned_away,
}

/// Several clients at both versions, which come at different times. Each of them gets each object
/// once, whatever the relay still has.
async fn late_subscribers_miss_nothing(client: Kind, server: Kind) {
    with_versions(async |version| {
        let cache = CacheSettings::default().with_max_cached_groups_per_track(2);
        let settings = RelaySettings::default().with_cache(cache);
        let net = Net::with(client, server, settings, Config::default());
        let publisher = net.connect(version).await;
        let stock = Arc::new(Stock::default());
        tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
        let namespace = publish_live(&publisher).await;
        let publish = async {
            for number in 0..100 {
                stock.push(number / 10, number % 10, vec![number as u8; 5000]);
                sleep(Duration::from_millis(5)).await;
            }
            stock.finish();
        };
        let subscribe = async |number: usize| {
            sleep(Duration::from_millis(60 * number as u64)).await;
            let version = [Draft18, Draft22][number % 2];
            let session = net.connect(version).await;
            let request = from_the_past(full_track_name("a"), LocationFilter::None);
            let mut subscription = session.subscribe(request).await.unwrap();
            let received = collect(&mut subscription).await.unwrap();
            let missing: Vec<_> = stock
                .objects()
                .into_iter()
                .filter(|(at, payload)| received.objects.get(at) != Some(payload))
                .map(|(at, _)| at)
                .collect();
            let others = &received.others;
            assert!(missing.is_empty(), "{version:?} {missing:?} {others:?}");
            assert_eq!(received.objects.len(), 100);
            session.close().await;
        };
        tokio::join!(
            publish,
            subscribe(0),
            subscribe(1),
            subscribe(2),
            subscribe(3),
            subscribe(4),
            subscribe(5),
        );
        namespace.publish_namespace_done();
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

async fn fetch(session: &MoQTSession, filter: LocationFilter) -> Collector {
    let fetch = Fetch::new(full_track_name("a"))
        .with_params(FetchParameters::default().with_filter(filter));
    let mut fetch = session.fetch(fetch).unwrap();
    let mut collector = Collector::default();
    while let Some(item) = fetch.next().await.unwrap() {
        collector.take(item);
    }
    collector
}

/// FETCH and TRACK_STATUS, with nobody else, and beside a live subscription.
async fn old_objects_come_from_the_cache_or_the_publisher(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let publisher = net.connect(version).await;
        let stock = Arc::new(Stock::default());
        tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
        let _namespace = publish_live(&publisher).await;
        for number in 0..50 {
            stock.push(number / 10, number % 10, vec![number as u8; 5000]);
        }
        let largest = AbsoluteLocation::new(4, 9);
        for version in [Draft18, Draft22] {
            let session = net.connect(version).await;
            let status = TrackStatus::new(full_track_name("a"));
            let status = session.track_status(status).await.unwrap();
            assert_eq!(status.largest, Some(largest));
            // The second time, some of them are in the cache.
            for _ in 0..2 {
                let all = fetch(&session, LocationFilter::None).await;
                assert_eq!(all.objects, stock.objects());
            }
            let group = LocationFilter::AbsoluteStartGroupEnd {
                start: AbsoluteLocation::new(2, 3),
                end_group: 2,
            };
            let (one, two) = tokio::join!(fetch(&session, group), fetch(&session, group));
            assert_eq!(one.objects, two.objects);
            let mut some = stock.objects();
            some.retain(|at, _| at.group == 2 && at.object >= 3);
            assert_eq!(one.objects, some);
            session.close().await;
        }
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

async fn next_publish(session: &MoQTSession) -> SubscriptionHandle {
    match session.next_request().await.unwrap().unwrap() {
        Request::Publish(request) => {
            assert_eq!(request.full_track_name, full_track_name("a"));
            request.accept(PublishOk::default()).unwrap()
        }
        other => panic!("{other:?}"),
    }
}

/// One group with one object.
async fn publish_object(track: &mut TrackPublisher, group: u64, size: usize) -> Result<(), Error> {
    let options = BeginSubgroupOptions::default().with_begins_with_first_object(true);
    let stream = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
    let mut stream = stream.await?;
    let header = ObjectHeader::new(group, 0).with_subgroup(0);
    let payload = Bytes::from(vec![group as u8; size]);
    stream.object(header, payload).await?;
    stream.end_of_subgroup()
}

fn track_ended() -> PublishDone {
    PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "")
}

/// PUBLISH, for those who have sent SUBSCRIBE_TRACKS before, and after.
async fn a_track_that_is_offered(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let mut subscribers = Vec::new();
        for version in [Draft18, Draft22] {
            let session = net.connect(version).await;
            let request = SubscribeTracks::new(live());
            let tracks = session.subscribe_tracks(request).await.unwrap();
            subscribers.push((session, tracks));
        }
        let publisher = net.connect(version).await;
        let request = PublishRequest::new(full_track_name("a"));
        let mut track = publisher.publish(request).await.unwrap();
        let mut subscriptions = Vec::new();
        for (session, _) in &subscribers {
            subscriptions.push(next_publish(session).await);
        }
        // Until somebody wants it.
        let ok = track.publish_ok().unwrap();
        let mut forward = ok.params.forward.unwrap_or(true);
        let mut updates = track.take_updates().unwrap();
        while !forward {
            let update = updates.next().await.unwrap().unwrap();
            forward = update.params.forward.unwrap_or(forward);
            update.accept(RequestUpdateOk::default()).unwrap();
        }
        for group in 0..20 {
            publish_object(&mut track, group, 3000).await.unwrap();
        }
        track.publish_done(track_ended()).unwrap();
        for mut subscription in subscriptions {
            let received = collect(&mut subscription).await.unwrap();
            let groups = received.objects.keys().map(|at| at.group);
            // The first ones may have been faster than PUBLISH_OK.
            let groups: Vec<_> = groups.collect();
            let expected: Vec<_> = (20 - groups.len() as u64..20).collect();
            assert_eq!(groups, expected);
            assert!(!groups.is_empty());
        }
        for (session, tracks) in subscribers {
            drop(tracks);
            session.close().await;
        }
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

/// Two with Range Filters, and one without. The publisher does not know of them, and the objects in
/// the cache are for all.
async fn each_subscriber_gets_what_passes_its_filters(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let publisher = net.connect(version).await;
        let stock = Arc::new(Stock::default());
        tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
        let _namespace = publish_live(&publisher).await;
        let ids = |start, end| RangeFilter::object_id(0, [start..=end]).unwrap();
        let publish = async {
            for number in 0..100 {
                stock.push(number / 10, number % 10, vec![number as u8; 3000]);
                sleep(Duration::from_millis(3)).await;
            }
            stock.finish();
        };
        let subscribe = async |filters: Vec<RangeFilter>, start: u64, end: u64| {
            sleep(Duration::from_millis(100)).await;
            let session = net.connect(Draft22).await;
            let mut request = from_the_past(full_track_name("a"), LocationFilter::None);
            request.params.range_filters = filters.clone();
            let mut subscription = session.subscribe(request).await.unwrap();
            let received = collect(&mut subscription).await.unwrap();
            let mut expected = stock.objects();
            expected.retain(|at, _| (start..=end).contains(&at.object));
            assert_eq!(received.objects, expected);

            let request = Fetch::new(full_track_name("a")).with_params(
                FetchParameters::default()
                    .with_filter(LocationFilter::AbsoluteStartGroupEnd {
                        start: AbsoluteLocation::new(5, 0),
                        end_group: 6,
                    })
                    .with_range_filters(filters),
            );
            let mut fetch = session.fetch(request).unwrap();
            let mut received = Collector::default();
            while let Some(item) = fetch.next().await.unwrap() {
                received.take(item);
            }
            expected.retain(|at, _| (5..=6).contains(&at.group));
            assert_eq!(received.objects, expected);
            session.close().await;
        };
        tokio::join!(
            publish,
            subscribe(vec![ids(2, 3)], 2, 3),
            subscribe(vec![ids(9, u64::MAX)], 9, 9),
            subscribe(vec![], 0, 9),
        );
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

/// Only tracks with this property come, and only some of their objects.
async fn only_tracks_that_pass_are_offered(client: Kind, server: Kind) {
    const LEVEL: u64 = 0x100;
    with_versions(async |version| {
        let net = Net::new(client, server);
        let subscriber = net.connect(Draft22).await;
        let level = RangeFilter::track_property(0, LEVEL, [1..=1]).unwrap();
        let groups = RangeFilter::object_id(0, [0..=0]).unwrap();
        let request = SubscribeTracks::new(live()).with_params(
            SubscribeTracksParameters::default().with_range_filters(vec![level, groups]),
        );
        let _tracks = subscriber.subscribe_tracks(request).await.unwrap();
        let publisher = net.connect(version).await;
        let mut others = Vec::new();
        for (name, level) in [("b", 2), ("a", 1)] {
            let mut request = PublishRequest::new(full_track_name(name));
            let property = (LEVEL, PropertyValue::Integer(level));
            request.extensions = encode_properties([property]).unwrap();
            let track = publisher.publish(request).await.unwrap();
            others.push(track);
        }
        let mut track = others.pop().unwrap();
        // This is `a`: the other one was published before.
        let mut subscription = next_publish(&subscriber).await;
        let ok = track.publish_ok().unwrap();
        let mut forward = ok.params.forward.unwrap_or(true);
        let mut updates = track.take_updates().unwrap();
        while !forward {
            let update = updates.next().await.unwrap().unwrap();
            forward = update.params.forward.unwrap_or(forward);
            update.accept(RequestUpdateOk::default()).unwrap();
        }
        // Until PUBLISH_OK is there, the first ones may be faster.
        for group in 0..5 {
            publish_object(&mut track, group, 3000).await.unwrap();
        }
        track.publish_done(track_ended()).unwrap();
        let received = collect(&mut subscription).await.unwrap();
        assert!(!received.objects.is_empty());
        drop(others);
        subscriber.close().await;
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

/// The publisher makes the next object only when the fast subscriber has the last one. The slow
/// one reads nothing until the end. A group is more than a stream may have under way, so the
/// relay gives up those that it would have to keep for the slow one, and goes on with the next.
async fn a_slow_subscriber_does_not_delay_the_others(client: Kind, server: Kind) {
    const GROUPS: u64 = 3;
    const OBJECTS: u64 = 50;
    const SIZE: usize = 50_000;
    const MAX_BYTES: usize = 500_000;
    with_versions(async |version| {
        let slow_version = version;
        let fast_version = if version == Draft18 { Draft22 } else { Draft18 };
        let settings = RelaySettings::default()
            .with_forwarder(ForwarderSettings::default().with_max_bytes(MAX_BYTES));
        let config =
            Config::default().with_settings(MoQSettings::default().with_buffering_thresholds(
                BufferingThresholds::default().with_per_session_send(100_000),
            ));
        let net = Net::with(client, server, settings, config);
        let publisher = net.connect(version).await;
        let _namespace = publish_live(&publisher).await;

        let fast = net.connect(fast_version).await;
        let slow = net.connect(slow_version).await;
        let request = || SubscribeRequest::new(full_track_name("a"));
        let accept = async {
            match publisher.next_request().await.unwrap().unwrap() {
                Request::Subscribe(request) => request.accept(SubscribeOk::default()).unwrap(),
                other => panic!("{other:?}"),
            }
        };
        let (mut track, reading) = tokio::join!(accept, fast.subscribe(request()));
        let mut reading = reading.unwrap();
        let mut paused = slow.subscribe(request()).await.unwrap();

        // The last group has only one object.
        for group in 0..=GROUPS {
            let options = BeginSubgroupOptions::default();
            let stream = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
            let mut stream = stream.await.unwrap();
            for id in 0..if group < GROUPS { OBJECTS } else { 1 } {
                let header = ObjectHeader::new(group, id).with_subgroup(0);
                let payload = Bytes::from(vec![id as u8; SIZE]);
                stream.object(header, payload.clone()).await.unwrap();
                loop {
                    match reading.next_object().await.unwrap().unwrap() {
                        ReceivedItem::Object(object) => {
                            assert_eq!((object.header.group, object.header.id), (group, id));
                            assert_eq!(object.payload, payload);
                            break;
                        }
                        ReceivedItem::Other(TrackItem::Reset { .. }) => {
                            panic!("it was fast enough")
                        }
                        _ => {}
                    }
                }
                let buffered = net.subgroup_bytes();
                assert!(buffered <= MAX_BYTES, "{buffered}");
            }
            stream.end_of_subgroup().unwrap();
        }
        track.publish_done(track_ended()).unwrap();
        while reading.next_object().await.unwrap().is_some() {}

        let (mut objects, mut resets) = (vec![0; GROUPS as usize + 1], 0);
        while let Some(item) = paused.next_object().await.unwrap() {
            match item {
                ReceivedItem::Object(object) => {
                    let count = &mut objects[object.header.group as usize];
                    // Until the stream ends, nothing is missing.
                    assert_eq!(object.header.id, *count);
                    *count += 1;
                }
                ReceivedItem::Other(TrackItem::Reset { code, .. }) => {
                    assert_eq!(code, ResetStreamErrorCode::TOO_FAR_BEHIND);
                    resets += 1;
                }
                _ => {}
            }
        }
        // It hears of every stream that it knows. The relay may also give up a group before it has begun
        // a stream for it.
        let given_up = &objects[..GROUPS as usize];
        assert!(given_up.iter().all(|count| *count < OBJECTS));
        let begun = given_up.iter().filter(|count| **count > 0).count() as u64;
        assert!(
            (begun.max(1)..=GROUPS).contains(&resets),
            "{resets} resets, {objects:?}"
        );
        assert_eq!(objects.last(), Some(&1), "{objects:?}");
        for session in [fast, slow, publisher] {
            session.close().await;
        }
        net.finish().await;
    })
    .await;
}

/// Each group is one stream, and one subscriber never reads. With fewer groups than the 1,024
/// streams that a peer may have open, the buffers would hide it if the relay waited for that one.
///
/// It prints what it measured, for comparisons: run it with `--release` and `--nocapture`.
async fn a_stalled_subscriber_costs_the_others_nothing(client: Kind, server: Kind) {
    const GROUPS: u64 = 3000;
    const SIZE: usize = 20_000;
    /// What the publisher may be ahead of the one that reads, far below what the relay keeps
    /// for a subscriber. So on a slow computer, the relay does not give up on that one either.
    const AHEAD: usize = 200;
    // It moves much more data than the others.
    with_versions_within(4 * LIMIT, async |version| {
        let max_bytes = RelaySettings::default().forwarder.max_bytes;
        assert!(AHEAD * SIZE < max_bytes / 2);
        let net = Net::new(client, server);
        let publisher = net.connect(version).await;
        let _namespace = publish_live(&publisher).await;
        let (fast, stalled) = (net.connect(version).await, net.connect(version).await);
        let request = || SubscribeRequest::new(full_track_name("a"));
        let accept = async {
            match publisher.next_request().await.unwrap().unwrap() {
                Request::Subscribe(request) => request.accept(SubscribeOk::default()).unwrap(),
                other => panic!("{other:?}"),
            }
        };
        let (mut track, reading) = tokio::join!(accept, fast.subscribe(request()));
        let mut reading = reading.unwrap();
        let unread = stalled.subscribe(request()).await.unwrap();

        let ahead = Semaphore::new(AHEAD);
        let start = Instant::now();
        let publish = async {
            for group in 0..GROUPS {
                ahead.acquire().await.unwrap().forget();
                publish_object(&mut track, group, SIZE).await.unwrap();
            }
            track.publish_done(track_ended()).unwrap();
        };
        let read = async {
            let (mut groups, mut most) = (BTreeSet::new(), 0);
            while let Some(item) = reading.next_object().await.unwrap() {
                if let ReceivedItem::Object(object) = item {
                    let group = object.header.group;
                    assert_eq!(object.payload, vec![group as u8; SIZE]);
                    assert!(groups.insert(group), "group {group} came twice");
                    ahead.add_permits(1);
                    most = most.max(net.subgroup_bytes());
                }
            }
            (groups, most)
        };
        let ((), (groups, most)) = tokio::join!(publish, read);
        let time = start.elapsed();
        println!(
            "{} {client:?} to {server:?}: {} of {GROUPS} groups in {} ms, at most {most} bytes \
             wait for the other",
            version.alpn(),
            groups.len(),
            time.as_millis(),
        );
        assert!(groups.into_iter().eq(0..GROUPS));
        assert!(most <= max_bytes, "{most}");

        drop(unread);
        for session in [fast, stalled, publisher] {
            session.close().await;
        }
        // The relay hears last of the one that did not read.
        while net.waiting_bytes() > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        net.finish().await;
    })
    .await;
}

/// Several sessions begin and end namespaces as fast as they can, and everybody hears of each. What
/// the relay has to tell them does not pile up, and the objects of another track come all the time.
async fn namespaces_that_come_and_go_cost_the_others_nothing(client: Kind, server: Kind) {
    const WATCHERS: usize = 16;
    const BUSY: usize = 4;
    const OBJECTS: u64 = 300;
    /// A slow computer stops here, with fewer objects.
    const ENOUGH: Duration = Duration::from_secs(5);
    /// What the relay takes, and what one event more can lead to for each session.
    const MOST: usize = 512 + 2 * (WATCHERS + BUSY + 2);
    with_versions(async |version| {
        let net = Net::new(client, server);
        let publisher = net.connect(version).await;
        let _namespace = publish_live(&publisher).await;
        let subscriber = net.connect(version).await;
        let request = SubscribeRequest::new(full_track_name("a"));
        let accept = async {
            match publisher.next_request().await.unwrap().unwrap() {
                Request::Subscribe(request) => request.accept(SubscribeOk::default()).unwrap(),
                other => panic!("{other:?}"),
            }
        };
        let (mut track, reading) = tokio::join!(accept, subscriber.subscribe(request));
        let mut reading = reading.unwrap();

        let mut tasks = Vec::new();
        for _ in 0..WATCHERS {
            let session = net.connect(version).await;
            let request = SubscribeNamespace::new(TrackNamespace::new(["busy"]));
            let mut namespaces = session.subscribe_namespace(request).await.unwrap();
            tasks.push(tokio::spawn(async move {
                let mut count = 0;
                while let Ok(Some(_)) = namespaces.next().await {
                    count += 1;
                }
                (session, count)
            }));
        }
        let is_over = Arc::new(Semaphore::new(0));
        let mut busy = Vec::new();
        for one in 0..BUSY {
            let (session, is_over) = (net.connect(version).await, is_over.clone());
            busy.push(tokio::spawn(async move {
                let mut count = 0;
                while is_over.available_permits() == 0 {
                    let names = (0..50).map(|name| {
                        let name = TrackNamespace::new(["busy".into(), format!("{one}/{name}")]);
                        session.publish_namespace(PublishNamespace::new(name))
                    });
                    let mut handles = Vec::new();
                    for handle in names {
                        handles.push(handle.await.unwrap());
                    }
                    count += handles.len();
                }
                (session, count)
            }));
        }

        let mut most = 0;
        let begin = Instant::now();
        for group in (0..OBJECTS).take_while(|_| begin.elapsed() < ENOUGH) {
            publish_object(&mut track, group, 1000).await.unwrap();
            let next = async {
                while !matches!(
                    reading.next_object().await.unwrap().unwrap(),
                    ReceivedItem::Object(_)
                ) {}
            };
            timeout(SECOND * 5, next).await.expect("it has to wait");
            most = most.max(net.relay.with(|relay| relay.num_commands()));
        }
        assert!(most <= MOST, "{most}");

        is_over.add_permits(1);
        for task in busy {
            let (session, count) = task.await.unwrap();
            assert!(count > 0);
            session.close().await;
        }
        for session in [subscriber, publisher] {
            session.close().await;
        }
        net.relay.close().await;
        for task in tasks {
            let (_, count) = task.await.unwrap();
            assert!(count > 0, "nobody told it");
        }
        net.finish().await;
    })
    .await;
}

/// It says how long. The relay has a clock only through its driver.
async fn a_subscriber_waits_for_its_publisher(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let subscriber = net.connect(Draft22).await;
        let mut request = SubscribeRequest::new(full_track_name("a")).with_params(
            SubscribeParameters::default().with_rendezvous_timeout(Duration::from_millis(50)),
        );
        match subscriber.subscribe(request.clone()).await {
            Err(Error::Request(error)) => assert_eq!(error.error_code, RequestErrorCode::TIMEOUT),
            other => panic!("{other:?}"),
        }
        request.params.rendezvous_timeout = Some(LIMIT);
        let publish = async {
            sleep(Duration::from_millis(50)).await;
            let publisher = net.connect(version).await;
            let stock = Arc::new(Stock::default());
            tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
            let namespace = publish_live(&publisher).await;
            (publisher, stock, namespace)
        };
        let (subscription, published) = tokio::join!(subscriber.subscribe(request), publish);
        let (publisher, stock, _namespace) = published;
        stock.push(0, 0, "hello");
        stock.finish();
        let received = collect(&mut subscription.unwrap()).await.unwrap();
        assert_eq!(received.objects, stock.objects());
        subscriber.close().await;
        publisher.close().await;
        net.finish().await;
    })
    .await;
}

/// Its session is gone without a word. The others learn that its namespace and its track are too.
async fn a_publisher_that_goes_away(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let mut watchers = Vec::new();
        for version in [Draft18, Draft22] {
            let session = net.connect(version).await;
            let request = SubscribeNamespace::new(TrackNamespace::default());
            let namespaces = session.subscribe_namespace(request).await.unwrap();
            watchers.push((session, namespaces));
        }
        let publisher = net.connect(version).await;
        let stock = Arc::new(Stock::default());
        let serve = tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
        let namespace = publish_live(&publisher).await;
        let mut subscriptions = Vec::new();
        for (session, namespaces) in &mut watchers {
            let event = namespaces.next().await.unwrap();
            assert_eq!(event, Some(NamespaceEvent::Namespace(live())));
            let request = SubscribeRequest::new(full_track_name("a"));
            subscriptions.push(session.subscribe(request).await.unwrap());
        }
        publisher.close().await;
        drop(namespace);
        let _ = serve.await.unwrap();
        for ((session, mut namespaces), mut subscription) in watchers.into_iter().zip(subscriptions)
        {
            let event = namespaces.next().await.unwrap();
            assert_eq!(event, Some(NamespaceEvent::NamespaceDone(live())));
            let received = collect(&mut subscription).await.unwrap();
            assert!(received.objects.is_empty());
            // Nobody else has it.
            let request = SubscribeRequest::new(full_track_name("a"));
            match session.subscribe(request).await {
                Err(Error::Request(error)) => {
                    assert_eq!(error.error_code, RequestErrorCode::DOES_NOT_EXIST);
                }
                other => panic!("{other:?}"),
            }
            session.close().await;
        }
        net.finish().await;
    })
    .await;
}

/// Whoever runs the relay throws away the task of a publisher. The relay forgets the session at
/// once, and the session refuses what comes to it.
async fn a_session_whose_task_is_aborted(client: Kind, server: Kind) {
    with_versions(async |version| {
        let net = Net::new(client, server);
        let subscriber = net.connect(Draft22).await;
        for round in 0..2 {
            let publisher = net.connect(version).await;
            let stock = Arc::new(Stock::default());
            tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));
            let _namespace = publish_live(&publisher).await;
            let request = SubscribeRequest::new(full_track_name("a"));
            let mut subscription = subscriber.subscribe(request.clone()).await.unwrap();
            if round == 1 {
                // The relay is as good as before.
                stock.push(0, 0, "hello");
                stock.finish();
                let received = collect(&mut subscription).await.unwrap();
                assert_eq!(received.objects, stock.objects());
                publisher.close().await;
                continue;
            }
            net.tasks.lock().unwrap()[1].abort();
            let end = timeout(SECOND, collect(&mut subscription)).await;
            assert!(end.expect("nobody says so").unwrap().objects.is_empty());
            for (session, expected) in [
                (&subscriber, RequestErrorCode::DOES_NOT_EXIST),
                (&publisher, RequestErrorCode::GOING_AWAY),
            ] {
                match session.subscribe(request.clone()).await {
                    Err(Error::Request(error)) => assert_eq!(error.error_code, expected),
                    other => panic!("{other:?}"),
                }
            }
        }
        // It does not wait for the one that is gone.
        timeout(SECOND, net.relay.close()).await.unwrap();
        net.finish().await;
    })
    .await;
}

/// To publish needs a token, one track is secret, and priorities may not change.
fn authorize(message: &ControlMessage) -> Result<(), RequestError> {
    let token = AuthToken::UseValue {
        token_type: 0,
        token_value: "publisher".into(),
    };
    let reason = match message {
        ControlMessage::PublishNamespace(it) if !it.auth_tokens.contains(&token) => "no token",
        ControlMessage::Publish(it) if !it.params.auth_tokens.contains(&token) => "no token",
        ControlMessage::Subscribe(it) if it.full_track_name == full_track_name("secret") => {
            "it is secret"
        }
        ControlMessage::RequestUpdate(it) if it.params.priority.is_some() => "no priorities",
        _ => return Ok(()),
    };
    Err(RequestError::new(RequestErrorCode::UNAUTHORIZED, reason))
}

/// The relay never hears of a request that is refused, and not of its end either.
async fn the_program_says_who_may_do_what(client: Kind, server: Kind) {
    with_versions(async |version| {
        let settings = RelaySettings::default();
        let relay = Relay::with_authorization(runtime(), settings, move |session, message| {
            assert_eq!(session.version(), version);
            authorize(message)
        });
        let net = Net::with_relay(client, server, relay, Config::default());
        #[track_caller]
        fn refused<T: std::fmt::Debug>(result: Result<T, Error>, reason: &str) {
            match result {
                Err(Error::Request(error)) => {
                    assert_eq!(error.error_code, RequestErrorCode::UNAUTHORIZED);
                    assert_eq!(error.reason_phrase, reason);
                }
                other => panic!("{other:?}"),
            }
        }

        let publisher = net.connect(version).await;
        let mut namespace = PublishNamespace::new(live());
        let request = PublishRequest::new(full_track_name("a"));
        refused(
            publisher.publish_namespace(namespace.clone()).await,
            "no token",
        );
        refused(publisher.publish(request).await, "no token");
        namespace.auth_tokens.push(AuthToken::UseValue {
            token_type: 0,
            token_value: "publisher".into(),
        });
        let _namespace = publisher.publish_namespace(namespace).await.unwrap();
        let stock = Arc::new(Stock::default());
        tokio::spawn(stock.clone().serve(runtime(), publisher.clone()));

        let subscriber = net.connect(version).await;
        let secret = SubscribeRequest::new(full_track_name("secret"));
        refused(subscriber.subscribe(secret.clone()).await, "it is secret");
        // This one is cancelled, before or after the relay has refused it.
        for wait in [0, 1, 5] {
            let request = subscriber.subscribe(secret.clone());
            let _ = timeout(Duration::from_millis(wait), request).await;
        }
        assert_eq!(net.relay.with(|relay| relay.num_tracks()), 0);

        let request = SubscribeRequest::new(full_track_name("a"));
        let mut subscription = subscriber.subscribe(request).await.unwrap();
        stock.push(0, 0, "hello");
        let object = loop {
            match subscription.next_object().await.unwrap() {
                Some(ReceivedItem::Object(object)) => break object,
                Some(_) => {}
                None => panic!("no object"),
            }
        };
        assert_eq!(object.payload, "hello");
        // A refused update ends its subscription, and the relay learns of that.
        let params = RequestUpdateParameters::default()
        .with_priority(1);
        refused(subscription.request_update(params).await, "no priorities");
        let received = collect(&mut subscription).await.unwrap();
        let is_failed = |item: &TrackItem| matches!(item, TrackItem::PublishDone(done) if done.status_code == PublishDoneStatusCode::UPDATE_FAILED);
        assert!(received.others.iter().any(is_failed), "{received:?}");
        while net.relay.with(|relay| relay.num_tracks()) > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        for session in [subscriber, publisher] {
            session.close().await;
        }
        net.finish().await;
    })
    .await;
}

async fn everybody_hears_a_goaway(client: Kind, server: Kind) {
    let test = async {
        let net = Net::new(client, server);
        let sessions = [net.connect(Draft18).await, net.connect(Draft22).await];
        // They are guests when they have their first answer.
        for session in &sessions {
            let request = SubscribeNamespace::new(live());
            drop(session.subscribe_namespace(request).await.unwrap());
        }
        let goaway = Goaway::default().with_timeout(SECOND);
        net.relay.goaway(&goaway);
        for session in sessions {
            match session.next_event().await.unwrap() {
                Some(Event::Goaway(goaway)) => log::debug!("{goaway:?}"),
                other => panic!("{other:?}"),
            }
            session.close().await;
        }
        net.relay.close().await;
        net.finish().await;
    };
    timeout(LIMIT, test).await.expect("this takes too long");
}

/// Its first requests are there before the server knows that it does not want this client.
async fn a_client_that_is_turned_away(client: Kind, server: Kind) {
    let test = async {
        let certificate = Certificate::new();
        let server = certificate.server(server, runtime());
        for version in [Draft18, Draft22] {
            let client = certificate.client(client, runtime(), version);
            let addr = server.local_addr().unwrap();
            let turn_away = async {
                let connection = poll_fn(|cx| server.poll_accept(cx)).await.unwrap();
                let config = Config::default();
                let session =
                    MoQTSession::<mode::Relay>::accept(runtime(), connection, config).await;
                let session = session.unwrap();
                sleep(Duration::from_millis(100)).await;
                let code = SessionCloseErrorCode::INVALID_PATH;
                session.close_with(code, "not here").await;
            };
            let ask = async {
                let uri = format!("moqt://{addr}");
                let config = Config::default();
                let session = MoQTSession::connect(runtime(), &*client, addr, &uri, config).await;
                let request = SubscribeNamespace::new(live());
                session.unwrap().subscribe_namespace(request).await
            };
            let ((), answer) = tokio::join!(turn_away, ask);
            let Err(Error::Closed { code, by_peer }) = answer else {
                panic!("{answer:?}");
            };
            assert_eq!((code, by_peer), (SessionCloseErrorCode::INVALID_PATH, true));
        }
        server.close();
    };
    timeout(LIMIT, test).await.expect("this takes too long");
}
