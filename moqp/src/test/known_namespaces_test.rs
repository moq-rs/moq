use crate::RequestId;
use crate::track::{KnownNamespaces, TrackNamespace};

fn name(path: &str) -> TrackNamespace {
    let fields = path.split('/').filter(|field| !field.is_empty());
    TrackNamespace::new(fields.map(str::to_owned))
}

const ONE: RequestId = RequestId::Local(1);
const TWO: RequestId = RequestId::Peer(2);

#[test]
fn a_namespace_from_two_sources_is_one() {
    let mut known = KnownNamespaces::default();
    assert!(known.insert(ONE, name("a/b")));
    assert!(!known.insert(TWO, name("a/b")));
    // A source that says it twice does not count twice.
    assert!(!known.insert(ONE, name("a/b")));
    assert!(!known.remove(&ONE, &name("a/b")));
    assert!(!known.remove(&ONE, &name("a/b")));
    assert!(known.contains(&name("a/b")));
    assert!(known.remove(&TWO, &name("a/b")));
    assert!(!known.contains(&name("a/b")));
    assert!(!known.remove(&TWO, &name("a/b")));
    assert!(known.insert(TWO, name("a/b")));
}

#[test]
fn a_source_that_ends_takes_what_only_it_had() {
    let mut known = KnownNamespaces::default();
    known.insert(ONE, name("a"));
    known.insert(ONE, name("b"));
    known.insert(ONE, name("c"));
    known.insert(TWO, name("b"));
    known.insert(TWO, name("d"));
    assert_eq!(known.remove_source(&ONE), [name("a"), name("c")]);
    assert_eq!(known.remove_source(&ONE), []);
    let everything = name("");
    let left: Vec<_> = known.matching(&everything).cloned().collect();
    assert_eq!(left, [name("b"), name("d")]);
}

#[test]
fn a_prefix_matches_whole_fields() {
    let mut known = KnownNamespaces::default();
    for path in ["a", "a/b", "a/b/c", "a/bb", "a/c", "aa", "b"] {
        known.insert(0, name(path));
    }
    let matching = |prefix: &str| {
        let prefix = name(prefix);
        known.matching(&prefix).cloned().collect::<Vec<_>>()
    };
    assert_eq!(matching("a/b"), [name("a/b"), name("a/b/c")]);
    let below_a = ["a", "a/b", "a/b/c", "a/bb", "a/c"];
    assert_eq!(matching("a"), below_a.map(name));
    assert_eq!(matching("").len(), 7);
    assert!(matching("x").is_empty());
}
