use moqp::{ControlMessage, TrackNamespace};

use super::{key, name};
use crate::relay::SessionId;
use crate::relay::namespaces::Namespaces;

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

/// However many publishers there are, a subscriber hears of a namespace once when it comes, and
/// once when it goes.
#[test]
fn news_come_once() {
    let mut namespaces = Namespaces::default();
    let (subscriber, room) = (key(9, 0), namespace(&["live", "room"]));
    namespaces.subscribe(subscriber, namespace(&["live"]));
    let mut news = Vec::new();
    let mut hear = |namespaces: &mut Namespaces| {
        news.clear();
        news.extend(namespaces.news_of(&room).iter().map(|(_, it)| show(it)));
        news.join(" ")
    };
    // Its own ones, it knows.
    namespaces.add_publisher(room.clone(), key(9, 2));
    assert_eq!(hear(&mut namespaces), "");
    namespaces.add_publisher(room.clone(), key(1, 0));
    let come = hear(&mut namespaces);
    assert!(come.starts_with('+'), "{come}");
    namespaces.add_publisher(room.clone(), key(2, 0));
    assert_eq!(hear(&mut namespaces), "");
    namespaces.remove_publisher(&room, key(1, 0));
    assert_eq!(hear(&mut namespaces), "");
    namespaces.remove_publisher(&room, key(2, 0));
    assert_eq!(hear(&mut namespaces), come.replace('+', "-"));
    assert_eq!(namespaces.news_for(subscriber), []);
}

/// What a new prefix leaves out is gone without a word.
#[test]
fn another_prefix_is_an_update() {
    let mut namespaces = Namespaces::default();
    for room in ["a", "b"] {
        namespaces.add_publisher(namespace(&["live", room]), key(1, 0));
    }
    let subscriber = key(9, 0);
    namespaces.subscribe(subscriber, namespace(&["live"]));
    assert_eq!(namespaces.news_for(subscriber).len(), 2);
    namespaces.subscribe(subscriber, namespace(&["live", "a"]));
    assert_eq!(namespaces.news_for(subscriber), []);
    namespaces.subscribe(subscriber, namespace(&["live"]));
    assert_eq!(namespaces.news_for(subscriber).len(), 1);
    namespaces.unsubscribe(subscriber);
    assert_eq!(namespaces.news_for(subscriber), []);
}
