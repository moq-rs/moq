//! The same program at both drafts. What it sees is compared as text, so an application need not
//! know which draft its peer speaks. The differences that are intended are in the tests at the end.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::proto::Version;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
use moqt::proto::filter::{LocationFilter, RangeFilter};
use moqt::proto::message::{
    Fetch, PublishDone, RequestError, RequestUpdateOk, SubscribeOk, SubscribeRequest,
};
use moqt::proto::object::{
    BeginSubgroupOptions, ObjectHeader, ObjectStatus, ReceivedItem, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::{FillParameters, GroupOrder, RequestUpdateParameters};
use moqt::proto::track::AbsoluteLocation;
use moqt::{Error, MoQTSession, Request, SubscriptionHandle};
use rstest::rstest;

use Version::{Draft18, Draft22};

use super::fetch_tests::with_sessions;
use super::handle_tests::{header, join, subscribed};
use super::live::full_track_name;
use super::stock::{Stock, from_the_past};
use crate::simulation::{Options, Simulation};

const fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

/// Runs the program at both drafts. It has to see the same.
fn the_same_at_both_drafts(
    program: impl AsyncFn(&Simulation, &MoQTSession, &MoQTSession) -> Vec<String>,
) -> Vec<String> {
    let [old, new] = [Draft18, Draft22].map(|version| {
        let mut seen = Vec::new();
        with_sessions(
            &Options::new(version),
            async |simulation, client, server| {
                seen = program(simulation, client, server).await;
                client.close().await;
            },
        );
        seen
    });
    assert_eq!(old, new, "draft 18 is on the left");
    new
}

/// An item without the numbers of streams, which mean nothing to the application.
fn show(item: &ReceivedItem) -> String {
    match item {
        ReceivedItem::Object(object) => {
            let (header, length) = (&object.header, object.payload.len());
            let (group, id, origin) = (header.group, header.id, object.origin);
            match header.status {
                ObjectStatus::Normal => format!("{origin:?} {group}.{id}: {length} bytes"),
                status => format!("{origin:?} {group}.{id}: {status:?}"),
            }
        }
        ReceivedItem::Other(TrackItem::PublishDone(done)) => {
            format!("done: {:?} {}", done.status_code, done.reason_phrase)
        }
        ReceivedItem::Other(TrackItem::BeginFill { .. }) => "a fill begins".to_owned(),
        ReceivedItem::Other(TrackItem::BeginFetch { .. }) => "a FETCH begins".to_owned(),
        ReceivedItem::Other(TrackItem::EndOfFetch { .. }) => "all of it".to_owned(),
        ReceivedItem::Other(TrackItem::BeginSubgroup { group, .. }) => format!("group {group}"),
        ReceivedItem::Other(TrackItem::EndOfSubgroup { .. }) => "end of a subgroup".to_owned(),
        other => panic!("{other:?}"),
    }
}

/// The whole subscription. Streams overtake each other, so only the last item has its place.
async fn read_all(subscription: &mut SubscriptionHandle) -> Vec<String> {
    let mut seen = Vec::new();
    while let Some(item) = subscription.next_object().await.unwrap() {
        seen.push(show(&item));
    }
    let last = seen.pop().unwrap();
    seen.sort_unstable();
    seen.push(last);
    seen
}

fn error(result: Result<impl Sized, Error>) -> String {
    match result {
        Err(Error::Request(error)) => format!("{:?}: {}", error.error_code, error.reason_phrase),
        Err(other) => panic!("{other:?}"),
        Ok(_) => "accepted".to_owned(),
    }
}

/// Serves the track from now on.
fn serve(simulation: &Simulation, server: &MoQTSession, stock: &Arc<Stock>) {
    let runtime = simulation.dyn_runtime();
    let serve = stock.clone().serve(runtime.clone(), server.clone());
    runtime.spawn(Box::pin(async {
        let _ = serve.await;
    }));
}

/// The fill of draft 22 is a joining FETCH at draft 18. Here, both are the same.
#[rstest]
#[case::everything(LocationFilter::None, 7)]
#[case::some_groups(LocationFilter::RelativeStart(2), 4)]
#[case::from_an_object(LocationFilter::AbsoluteStart(at(1, 2)), 2)]
#[case::a_range(LocationFilter::AbsoluteRange { start: at(0, 1), end: at(1, 1) }, 4)]
#[case::nothing(LocationFilter::AbsoluteStart(at(9, 0)), 0)]
fn the_past_and_the_present(#[case] start: LocationFilter, #[case] filled: usize) {
    let seen = the_same_at_both_drafts(async |simulation, client, server| {
        let stock = Arc::new(Stock::default());
        serve(simulation, server, &stock);
        for number in 0..7 {
            stock.push(number / 3, number % 3, vec![0; 1000]);
        }
        let request = from_the_past(full_track_name("a"), start);
        let mut subscription = client.subscribe(request).await.unwrap();
        for number in 7..12 {
            stock.push(number / 3, number % 3, vec![0; 2000]);
        }
        stock.finish();
        let largest = subscription.subscribe_ok().unwrap().largest;
        let mut seen = read_all(&mut subscription).await;
        seen.push(format!("{largest:?}"));
        seen
    });
    let count = |text: &str| seen.iter().filter(|line| line.starts_with(text)).count();
    assert_eq!((count("Fill "), count("Live ")), (filled, 5), "{seen:#?}");
    assert_eq!(count("a fill begins"), usize::from(filled > 0));
}

/// What an update does, and who hears of it.
#[test]
fn updates() {
    let seen = the_same_at_both_drafts(async |simulation, client, server| {
        let mut seen = Vec::new();
        let (mut subscription, mut track) = subscribed(client, server, "a").await;
        let mut updates = track.take_updates().unwrap();
        let mut changes = vec![RequestUpdateParameters::default(); 5];
        changes[0].priority = Some(7);
        changes[1].forward = Some(false);
        changes[2].forward = Some(true);
        changes[3].filter = Some(LocationFilter::AbsoluteStart(at(3, 0)));
        // The last one is refused, which ends the subscription.
        for (number, params) in (0..).zip(changes) {
            let answer = async {
                let update = updates.next().await.unwrap().unwrap();
                let params = format!("{:?}", update.params);
                if number < 4 {
                    update.accept(RequestUpdateOk::default()).unwrap();
                } else {
                    let code = RequestErrorCode::EXCESSIVE_LOAD;
                    update.reject(RequestError::new(code, "too often")).unwrap();
                }
                params
            };
            let (result, params) = join(subscription.request_update(params), answer).await;
            seen.push(format!("{params} -> {}", error(result)));
            if number < 4 {
                let payload = Bytes::from(vec![0; 10]);
                let sent = track.datagram(ObjectHeader::new(number, 0), payload, false);
                seen.push(format!("group {number}: {:?}", sent.is_ok()));
                simulation.runtime.sleep(Duration::from_millis(200)).await;
            }
        }
        seen.extend(read_all(&mut subscription).await);
        seen
    });
    let objects: Vec<_> = seen.iter().filter(|it| it.starts_with("Live")).collect();
    // Group 1 came during the pause, and the filter begins with group 3.
    assert_eq!(
        objects,
        [
            "Live 0.0: 10 bytes",
            "Live 2.0: 10 bytes",
            "Live 3.0: 10 bytes"
        ],
        "{seen:#?}"
    );
    assert!(seen.iter().any(|it| it.contains("too often")), "{seen:#?}");
    let end = format!("done: {:?} ", PublishDoneStatusCode::UPDATE_FAILED);
    assert!(seen.last().unwrap().starts_with(&end), "{seen:#?}");
}

/// A track may end with an object that says so, and always ends with a reason.
#[rstest]
#[case(PublishDoneStatusCode::TRACK_ENDED, "that was it")]
#[case(PublishDoneStatusCode::GOING_AWAY, "")]
fn the_end_of_a_track(#[case] status: PublishDoneStatusCode, #[case] reason: &'static str) {
    let seen = the_same_at_both_drafts(async |_, client, server| {
        let (mut subscription, mut track) = subscribed(client, server, "a").await;
        for group in 0..2 {
            let (zero, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
            let stream = track.begin_subgroup(group, zero, None, options);
            let mut stream = stream.await.unwrap();
            let payload = Bytes::from(vec![0; 5000]);
            stream.object(header(group, 0), payload).await.unwrap();
            let mut last = header(group, 1);
            last.status = match group {
                0 => ObjectStatus::EndOfGroup,
                _ => ObjectStatus::EndOfTrack,
            };
            stream.object(last, Bytes::new()).await.unwrap();
            stream.end_of_subgroup().unwrap();
        }
        track
            .publish_done(PublishDone::new(status, reason))
            .unwrap();
        read_all(&mut subscription).await
    });
    assert_eq!(seen.len(), 9, "{seen:#?}");
    assert!(seen.last().unwrap().ends_with(reason));
}

/// Objects of the past, in both orders, and a range that has nothing.
#[test]
fn fetches() {
    let seen = the_same_at_both_drafts(async |simulation, client, server| {
        let stock = Arc::new(Stock::default());
        serve(simulation, server, &stock);
        let mut seen = Vec::new();
        let orders = [None, Some(GroupOrder::NewestFirst)];
        for (number, order) in (0..).zip(orders) {
            for object in 0..3 {
                stock.push(number, object, vec![0; 3000]);
            }
            for filter in [
                LocationFilter::None,
                LocationFilter::AbsoluteRange {
                    start: at(0, 1),
                    end: at(1, 1),
                },
                LocationFilter::AbsoluteStart(at(7, 0)),
            ] {
                let mut request = Fetch::new(full_track_name("a"));
                request.params.filter = Some(filter);
                request.params.group_order = order;
                let mut fetch = client.fetch(request).unwrap();
                loop {
                    match fetch.next_object().await {
                        Ok(Some(item)) => seen.push(show(&item)),
                        Ok(None) => break,
                        refused => {
                            seen.push(error(refused));
                            break;
                        }
                    }
                }
                if let Ok(ok) = fetch.fetch_ok().await {
                    seen.push(format!("up to {:?}, {}", ok.end_location, ok.end_of_track));
                }
            }
        }
        seen
    });
    let refused = seen.iter().filter(|it| it.contains("there is nothing"));
    assert_eq!(refused.count(), 2, "{seen:#?}");
}

/// What the publisher says when it refuses arrives as it is.
#[test]
fn refusals() {
    let seen = the_same_at_both_drafts(async |_, client, server| {
        let mut seen = Vec::new();
        for (code, reason) in [
            (RequestErrorCode::UNAUTHORIZED, "not you"),
            (RequestErrorCode::DOES_NOT_EXIST, ""),
            (RequestErrorCode::EXCESSIVE_LOAD, "later"),
        ] {
            let refuse = async {
                let request = server.next_request().await.unwrap().unwrap();
                request.reject(RequestError::new(code, reason)).unwrap();
            };
            let request = from_the_past(full_track_name("a"), LocationFilter::None);
            let (result, ()) = join(client.subscribe(request), refuse).await;
            seen.push(error(result));
        }
        seen
    });
    assert_eq!(seen.len(), 3);
}

// ---------------------------------------------------------------------------
// What is different, and is meant to be

/// Draft 22 may have several subscriptions to one track, and draft 18 only one in each session (5.1).
#[rstest]
fn two_subscriptions_to_one_track(#[values(Draft18, Draft22)] version: Version) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let (_subscription, _track) = subscribed(client, server, "a").await;
        let request = SubscribeRequest::new(full_track_name("a"));
        let accept = async {
            if version == Draft22
                && let Some(Request::Subscribe(request)) = server.next_request().await.unwrap()
            {
                drop(request.accept(SubscribeOk::default()).unwrap());
            }
        };
        let (second, ()) = join(client.subscribe(request), accept).await;
        match second {
            Ok(_) => assert_eq!(version, Draft22),
            Err(Error::Api(moqt::proto::Error::NotSupported(_))) => assert_eq!(version, Draft18),
            other => panic!("{other:?}"),
        }
    });
}

/// Draft 18 has no words for these. They fail at once, and nothing goes out, so the subscription goes
/// on.
#[rstest]
fn what_only_draft_22_can_ask_for(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_fill: bool,
) {
    with_sessions(&Options::new(version), async |_, client, server| {
        let (mut subscription, mut track) = subscribed(client, server, "a").await;
        let mut updates = track.take_updates().unwrap();
        let mut params = RequestUpdateParameters::default();
        if is_fill {
            params.fill = Some(FillParameters::default());
        } else {
            params.range_filters = vec![RangeFilter::object_id(0, std::iter::once(0..=4)).unwrap()];
        }
        let accept = async {
            if version == Draft22 {
                let update = updates.next().await.unwrap().unwrap();
                update.accept(RequestUpdateOk::default()).unwrap();
            }
        };
        let (result, ()) = join(subscription.request_update(params), accept).await;
        match result {
            Ok(_) => assert_eq!(version, Draft22),
            Err(Error::Api(moqt::proto::Error::NotSupported(_))) => assert_eq!(version, Draft18),
            other => panic!("{other:?}"),
        }
        let payload = Bytes::from_static(b"x");
        track
            .datagram(ObjectHeader::new(0, 0), payload, false)
            .unwrap();
        let item = subscription.next_object().await.unwrap();
        assert!(matches!(item, Some(ReceivedItem::Object(_))), "{item:?}");
    });
}
