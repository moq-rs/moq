use moqp::message::ControlMessage;
use moqp::track::TrackNamespace;

use super::{key, name};
use crate::relay::namespaces::Namespaces;
use crate::relay::{RequestKey, SessionId};

fn namespace(fields: &[&'static str]) -> TrackNamespace {
    TrackNamespace::new(fields.iter().copied())
}

/// In short: `+` for a namespace that has come, and `-` for one that has gone.
fn show(message: &ControlMessage) -> String {
    match message {
        ControlMessage::Namespace(it) => format!("+{:?}", it.track_namespace_suffix),
        ControlMessage::NamespaceDone(it) => format!("-{:?}", it.track_namespace_suffix),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_best_publisher_comes_first() {
    let mut namespaces = Namespaces::default();
    namespaces.add_publisher(namespace(&["live"]), key(1, 0));
    namespaces.add_publisher(namespace(&["live"]), key(2, 0));
    namespaces.add_publisher(namespace(&[]), key(3, 0));
    namespaces.add_publisher(namespace(&["other"]), key(4, 0));
    // The same session with two namespaces is one publisher.
    namespaces.add_publisher(namespace(&[]), key(2, 2));
    let publishers = namespaces.publishers_of(&name("a"));
    assert_eq!(publishers, [2, 1, 3].map(SessionId));

    namespaces.remove_publisher(&namespace(&["live"]), key(2, 0));
    let publishers = namespaces.publishers_of(&name("a"));
    assert_eq!(publishers, [1, 2, 3].map(SessionId));
}

/// All that this subscriber has to hear.
fn hear(namespaces: &mut Namespaces, subscriber: RequestKey) -> String {
    let news = std::iter::from_fn(|| namespaces.poll_news(subscriber));
    let news: Vec<_> = news.map(|message| show(&message)).collect();
    assert!(!namespaces.has_news(subscriber));
    news.join(" ")
}

/// However many publishers there are, a subscriber hears of a namespace once when it comes, and
/// once when it goes.
#[test]
fn news_come_once() {
    let mut namespaces = Namespaces::default();
    let (subscriber, room) = (key(9, 0), namespace(&["live", "room"]));
    namespaces.subscribe(subscriber, namespace(&["live"]));
    let mut after = |change: fn(&mut Namespaces, TrackNamespace, RequestKey), publisher| {
        change(&mut namespaces, room.clone(), publisher);
        let has_news = namespaces.has_news(subscriber);
        assert_eq!(namespaces.check(&room), [(subscriber, has_news)]);
        hear(&mut namespaces, subscriber)
    };
    fn come(namespaces: &mut Namespaces, name: TrackNamespace, key: RequestKey) {
        namespaces.add_publisher(name.clone(), key);
        namespaces.check(&name);
    }
    fn go(namespaces: &mut Namespaces, name: TrackNamespace, key: RequestKey) {
        namespaces.remove_publisher(&name, key);
        namespaces.check(&name);
    }
    // Its own ones, it knows.
    assert_eq!(after(come, key(9, 2)), "");
    let news = after(come, key(1, 0));
    assert!(news.starts_with('+'), "{news}");
    assert_eq!(after(come, key(2, 0)), "");
    assert_eq!(after(go, key(1, 0)), "");
    assert_eq!(after(go, key(2, 0)), news.replace('+', "-"));
}

/// Nobody hears of what has gone again in the meantime, so a publisher cannot fill a queue.
#[test]
fn news_that_are_old_do_not_count() {
    let mut namespaces = Namespaces::default();
    let (subscriber, publisher) = (key(9, 0), key(1, 0));
    namespaces.subscribe(subscriber, namespace(&["live"]));
    let (one, two) = (namespace(&["live", "1"]), namespace(&["live", "2"]));
    namespaces.add_publisher(one.clone(), publisher);
    assert_eq!(namespaces.check(&one), [(subscriber, true)]);
    hear(&mut namespaces, subscriber);

    for _ in 0..3 {
        namespaces.remove_publisher(&one, publisher);
        assert_eq!(namespaces.check(&one), [(subscriber, true)]);
        namespaces.add_publisher(two.clone(), publisher);
        namespaces.check(&two);
        assert_eq!(namespaces.num_changed(), 2);
        namespaces.add_publisher(one.clone(), publisher);
        namespaces.check(&one);
        namespaces.remove_publisher(&two, publisher);
        assert_eq!(namespaces.check(&two), [(subscriber, false)]);
        assert_eq!(namespaces.num_changed(), 0);
    }
    assert_eq!(hear(&mut namespaces, subscriber), "");
}

/// What a new prefix leaves out is gone without a word.
#[test]
fn another_prefix_is_an_update() {
    let mut namespaces = Namespaces::default();
    for room in ["a", "b"] {
        namespaces.add_publisher(namespace(&["live", room]), key(1, 0));
    }
    let subscriber = key(9, 0);
    let mut after = |fields| {
        namespaces.subscribe(subscriber, namespace(fields));
        hear(&mut namespaces, subscriber).matches('+').count()
    };
    assert_eq!(after(&["live"]), 2);
    assert_eq!(after(&["live", "a"]), 0);
    assert_eq!(after(&["live"]), 1);
    // Also if it has not heard of the old one yet.
    namespaces.subscribe(subscriber, namespace(&["other"]));
    namespaces.subscribe(subscriber, namespace(&["live"]));
    namespaces.subscribe(subscriber, namespace(&["live", "b"]));
    assert_eq!(namespaces.num_changed(), 1);
    namespaces.unsubscribe(subscriber);
    assert_eq!(hear(&mut namespaces, subscriber), "");
}
