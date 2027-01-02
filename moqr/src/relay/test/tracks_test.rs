use moqp::RequestId;
use moqp::message::{RequestUpdateOk, SubscribeRequest};
use moqp::parameter::SubscribeParameters;

use super::{at, datagram, key, name};
use crate::ForwarderSettings;
use crate::relay::RequestKey;
use crate::relay::TrackId;
use crate::relay::tracks::{News, Track, Tracks, Waiting};

const ID: TrackId = TrackId(1);

/// A track with a subscriber that waits, and our SUBSCRIBE on its way.
fn subscribed(forward: bool) -> Tracks {
    let mut tracks = Tracks::default();
    tracks.insert(ID, name("a"));
    let track = tracks.get_mut(ID).unwrap();
    let request = SubscribeRequest::new(name("a"))
        .with_params(SubscribeParameters::default().with_forward(forward));
    track.add_waiting(key(1, 0), request);
    let ours = track.subscribe_request();
    assert_eq!(ours.params.forward, (!forward).then_some(false));
    track.set_subscribed(key(2, 1), &ours);
    tracks
}

fn establish(track: &mut Track) {
    let extensions = Default::default();
    track.establish(Some(at(3, 0)), extensions, ForwarderSettings::default());
}

/// An ended track goes on for those who have it, and the next one gets the name.
#[test]
fn a_name_can_go_to_another_track() {
    let mut tracks = subscribed(true);
    tracks.release_name(ID);
    assert!(tracks.named(&name("a")).is_none());
    let other = TrackId(2);
    tracks.insert(other, name("a"));
    // It is not the name of the old one any more.
    tracks.release_name(ID);
    assert_eq!(tracks.named(&name("a")).unwrap().0, other);

    assert!(!tracks.remove_if_unused(ID));
    let track = tracks.get_mut(ID).unwrap();
    track.remove_waiting(key(1, 0));
    assert_eq!(track.take_upstream(), Some(key(2, 1)));
    assert!(tracks.remove_if_unused(ID) && tracks.remove_if_unused(other));
    assert!(tracks.leftovers().iter().all(|(_, left)| *left == 0));
}

fn keys(waiting: Vec<Waiting>) -> Vec<RequestKey> {
    waiting.into_iter().map(|waiting| waiting.key).collect()
}

/// Nobody gets an answer before the publisher has given its own.
#[test]
fn who_waits_gets_a_turn_after_the_publisher() {
    let mut tracks = subscribed(true);
    let track = tracks.get_mut(ID).unwrap();
    assert!(track.take_waiting().is_empty());
    establish(track);
    assert_eq!(keys(track.take_waiting()), [key(1, 0)]);
    assert!(track.take_waiting().is_empty());
}

#[test]
fn a_publisher_that_nobody_needs_is_cancelled() {
    let mut tracks = subscribed(true);
    let track = tracks.get_mut(ID).unwrap();
    assert!(track.poll_news().is_none());
    track.remove_waiting(key(1, 0));
    let news = track.poll_news();
    assert!(
        matches!(news, Some(News::Cancel(it)) if it == key(2, 1)),
        "{news:?}"
    );
    assert!(track.poll_news().is_none());
}

/// Whoever wants data while the publisher is paused waits for its answer, and so does the data:
/// the answer tells which of it is new.
#[test]
fn a_paused_publisher_starts_again() {
    let mut tracks = subscribed(false);
    let track = tracks.get_mut(ID).unwrap();
    establish(track);
    assert!(!track.take_waiting().is_empty());
    track.add_waiting(key(3, 0), SubscribeRequest::new(name("a")));
    assert!(track.take_waiting().is_empty());
    let Some(News::Update(_, params)) = track.poll_news() else {
        panic!("no update");
    };
    assert_eq!(params.forward, Some(true));
    let update = RequestId::Local(2);
    track.set_updating(update, true);
    assert!(track.poll_news().is_none());

    assert!(track.is_holding(key(2, 1)));
    for group in [4, 5] {
        assert!(track.hold(datagram(group)).is_none());
    }
    assert!(tracks.held_bytes() > 0);
    let track = tracks.get_mut(ID).unwrap();
    let ok = RequestUpdateOk::default().with_largest(at(4, 0));
    assert!(track.on_updated(key(2, 9), &ok).is_none());
    let released = track.on_updated((key(2, 1).0, update), &ok).unwrap();
    assert_eq!((released.old.len(), released.new.len()), (1, 1));
    assert!(!track.is_holding(key(2, 1)));
    assert_eq!(keys(track.take_waiting()), [key(3, 0)]);
    assert_eq!(tracks.held_bytes(), 0);
}

/// The one that has failed is not asked again, until there is something new.
#[test]
fn a_publisher_may_fail() {
    let mut tracks = subscribed(true);
    let track = tracks.get_mut(ID).unwrap();
    assert!(!track.lose_upstream(key(7, 1)));
    assert!(track.lose_upstream(key(2, 1)));
    assert!(track.has_failed(key(2, 1).0) && track.upstream_key().is_none());
    assert_eq!(track.set_published(key(2, 4), true), None);
    assert!(!track.has_failed(key(2, 1).0));
    assert_eq!(track.set_published(key(3, 0), true), Some(key(2, 4)));
}
