//! Range Filters of draft 22: the applications write and read as always, and the sessions leave
//! out what does not pass.

use std::sync::Arc;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::filter::{LocationFilter, RangeFilter, RangeFilterType};
use moqt::proto::message::{
    Fetch, PublishDone, PublishOk, PublishRequest, RequestUpdateOk, Setup, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksOk,
};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqt::proto::parameter::{
    FetchParameters, RequestUpdateParameters, SubscribeParameters, SubscribeTracksParameters,
};
use moqt::proto::property::{Extensions, PropertyValue, encode_properties};
use moqt::proto::track::AbsoluteLocation;
use moqt::{Config, Error, MoQTSession, Request, TrackPublisher};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::fetch_tests::with_sessions;
use super::handle_tests::join;
use super::live::full_track_name;
use super::stock::{Collector, Stock, collect, from_the_past};
use crate::simulation::Options;

/// Properties that no draft has: of an object, and of a track.
const KEY_FRAME: u64 = 0x100;
const LEVEL: u64 = 0x102;

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn with_property(key: u64, value: u64) -> Extensions {
    encode_properties([(key, PropertyValue::Integer(value))]).unwrap()
}

fn ids(start: u64, end: u64) -> RangeFilter {
    RangeFilter::object_id(0, [start..=end]).unwrap()
}

/// Ten objects, as in every group here. The first one is a key frame.
async fn write_group(track: &mut TrackPublisher, group: u64) -> Result<(), Error> {
    let options = BeginSubgroupOptions::default();
    let stream = track.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
    let mut stream = stream.await?;
    for id in 0..10 {
        let header = ObjectHeader::new(group, id)
            .with_subgroup(0)
            .with_extensions(with_property(KEY_FRAME, u64::from(id == 0)));
        let payload = Bytes::from(vec![id as u8; 3000]);
        stream.object(header, payload).await?;
    }
    stream.end_of_subgroup()
}

fn end(track: TrackPublisher) {
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    track.publish_done(done).unwrap();
}

async fn accept_subscribe(session: &MoQTSession) -> TrackPublisher {
    match session.next_request().await.unwrap() {
        Some(Request::Subscribe(request)) => request.accept(SubscribeOk::default()).unwrap(),
        other => panic!("{other:?}"),
    }
}

/// The locations that have come, and each object is whole.
fn locations(received: &Collector) -> Vec<(u64, u64)> {
    for (at, payload) in &received.objects {
        assert_eq!(*payload, vec![at.object as u8; 3000]);
    }
    let locations = received.objects.keys();
    locations.map(|at| (at.group, at.object)).collect()
}

/// One property, or one of two IDs. Then only the IDs change.
#[test]
fn a_subscription_with_range_filters() {
    with_sessions(&Options::new(Draft22), async |_, client, server| {
        let request = SubscribeRequest::new(full_track_name("a")).with_params(
            SubscribeParameters::default().with_range_filters(vec![
                RangeFilter::object_property(0, KEY_FRAME, [1..=1]).unwrap(),
                RangeFilter::object_id(1, [4..=4, 6..=6]).unwrap(),
            ]),
        );
        let (subscription, mut track) =
            join(client.subscribe(request), accept_subscribe(server)).await;
        let mut subscription = subscription.unwrap();
        let publish = async {
            let mut updates = track.take_updates().unwrap();
            write_group(&mut track, 0).await.unwrap();
            let update = updates.next().await.unwrap().unwrap();
            update.accept(RequestUpdateOk::default()).unwrap();
            write_group(&mut track, 1).await.unwrap();
            end(track);
        };
        let receive = async {
            let mut received = Collector::default();
            while received.objects.len() < 3 {
                received.take(subscription.next().await.unwrap().unwrap());
            }
            let params = RequestUpdateParameters::default()
                .with_range_filters(vec![RangeFilter::object_id(1, [8..=u64::MAX]).unwrap()]);
            subscription.request_update(params).await.unwrap();
            while let Some(item) = subscription.next().await.unwrap() {
                received.take(item);
            }
            received
        };
        let ((), received) = join(publish, receive).await;
        let expected = [(0, 0), (0, 4), (0, 6), (1, 0), (1, 8), (1, 9)];
        assert_eq!(locations(&received), expected);
    });
}

/// The publisher answers as always. What is left out has a gap, which says that there is more.
#[test]
fn a_fetch_and_a_fill_with_range_filters() {
    with_sessions(
        &Options::new(Draft22),
        async |simulation, client, server| {
            let stock = Arc::new(Stock::default());
            for group in 0..3 {
                for id in 0..10 {
                    stock.push(group, id, vec![id as u8; 3000]);
                }
            }
            let runtime = simulation.runtime.clone();
            let serve = stock.clone().serve(Arc::new(runtime), server.clone());
            let ask = async {
                let fetch = Fetch::new(full_track_name("a")).with_params(
                    FetchParameters::default()
                        .with_filter(LocationFilter::AbsoluteStart(at(1, 0)))
                        .with_range_filters(vec![ids(7, 8)]),
                );
                let mut fetch = client.fetch(fetch).unwrap();
                let mut received = Collector::default();
                while let Some(item) = fetch.next().await.unwrap() {
                    received.take(item);
                }
                assert_eq!(locations(&received), [(1, 7), (1, 8), (2, 7), (2, 8)]);
                let is_gap =
                    |item: &TrackItem| matches!(item, TrackItem::EndOfNonExistentRange { .. });
                assert!(!received.others.iter().any(is_gap));

                let mut request = from_the_past(full_track_name("a"), LocationFilter::None);
                request.params.range_filters = vec![ids(3, 3)];
                let mut subscription = client.subscribe(request).await.unwrap();
                for id in 0..10 {
                    stock.push(3, id, vec![id as u8; 3000]);
                }
                stock.finish();
                let received = collect(&mut subscription).await.unwrap();
                assert_eq!(locations(&received), [(0, 3), (1, 3), (2, 3), (3, 3)]);
                client.close().await;
            };
            join(serve, ask).await.0.unwrap();
        },
    );
}

/// The publisher learns at once that a track is not wanted, and nothing is sent.
#[test]
fn tracks_that_do_not_pass() {
    with_sessions(&Options::new(Draft22), async |_, client, server| {
        let request = SubscribeTracks::new(full_track_name("a").track_namespace).with_params(
            SubscribeTracksParameters::default().with_range_filters(vec![
                RangeFilter::track_property(0, LEVEL, [2..=3]).unwrap(),
                ids(9, 9),
            ]),
        );
        let accept = async {
            match server.next_request().await.unwrap() {
                Some(Request::SubscribeTracks(request)) => {
                    request.accept(SubscribeTracksOk::default()).unwrap()
                }
                other => panic!("{other:?}"),
            }
        };
        let (tracks, _publisher) = join(client.subscribe_tracks(request), accept).await;
        let _tracks = tracks.unwrap();
        for level in 1..=4 {
            let request = PublishRequest::new(full_track_name("a"))
                .with_extensions(with_property(LEVEL, level));
            if !(2..=3).contains(&level) {
                let result = server.publish(request).await;
                assert!(matches!(result, Err(Error::Api(_))), "{result:?}");
                continue;
            }
            let publish = async {
                let mut track = server.publish(request).await.unwrap();
                write_group(&mut track, level).await.unwrap();
                end(track);
            };
            let receive = async {
                match client.next_request().await.unwrap() {
                    Some(Request::Publish(request)) => {
                        assert_eq!(request.extensions, with_property(LEVEL, level));
                        let mut subscription = request.accept(PublishOk::default()).unwrap();
                        collect(&mut subscription).await.unwrap()
                    }
                    other => panic!("{other:?}"),
                }
            };
            let ((), received) = join(publish, receive).await;
            assert_eq!(locations(&received), [(level, 9)]);
        }
    });
}

/// Whoever connects can set the limit, whatever version comes out of it.
#[rstest]
fn filters_that_the_peer_does_not_take(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 1)] limit: u64,
) {
    let mut options = Options::new(version);
    let config = Config::default().with_setup(Setup::default().with_max_filter_ranges(limit));
    options.server = config;
    with_sessions(&options, async |_, client, server| {
        let subscribe = |filters: &[RangeFilter]| {
            let request = SubscribeRequest::new(full_track_name("a"))
                .with_params(SubscribeParameters::default().with_range_filters(filters.to_vec()));
            client.subscribe(request)
        };
        let is_not_supported =
            |error: &Error| matches!(error, Error::Api(moqt::proto::Error::NotSupported(_)));
        let two = [ids(1, 1), RangeFilter::subgroup(0, [0..=0]).unwrap()];
        let error = subscribe(&two).await.unwrap_err();
        let has_none = version == Draft18 || limit == 0;
        assert_eq!(is_not_supported(&error), has_none, "{error:?}");
        let remove = [RangeFilter::remove(RangeFilterType::Priority)];
        if has_none {
            assert!(is_not_supported(&subscribe(&remove).await.unwrap_err()));
        } else {
            let (one, track) = join(subscribe(&two[..1]), accept_subscribe(server)).await;
            drop(one.unwrap());
            drop(track);
        }
        // It has cost nothing.
        let (subscription, mut track) = join(subscribe(&[]), accept_subscribe(server)).await;
        let publish = async {
            write_group(&mut track, 0).await.unwrap();
            end(track);
        };
        let mut subscription = subscription.unwrap();
        let ((), received) = join(publish, collect(&mut subscription)).await;
        assert_eq!(received.unwrap().objects.len(), 10);
    });
}
