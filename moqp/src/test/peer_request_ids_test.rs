use std::collections::BTreeSet;

use super::moq_session_test_common::Choices;
use crate::peer_request_ids::PeerRequestIds;

#[test]
fn request_ids_in_any_order() {
    for seed in 1..200 {
        let mut random = Choices::random(seed * 7919);
        let first = seed % 2;
        let mut ids = PeerRequestIds::new(first);
        let mut seen = BTreeSet::new();
        for _ in 0..100 {
            let id = random.next(60) as u64;
            let is_new = id % 2 == first && seen.insert(id);
            assert_eq!(ids.insert(id), is_new, "{id}");
            let next = seen.last().map_or(first, |last| last + 2);
            assert_eq!(ids.next(), next);
        }
    }
}

#[test]
fn request_ids_at_the_limits() {
    let mut ids = PeerRequestIds::new(1);
    assert!(ids.insert(u64::MAX));
    assert!(!ids.insert(u64::MAX));
    assert_eq!(ids.next(), u64::MAX);
    assert!(!ids.insert(0));

    // Every second one is missing. The oldest gaps are forgotten.
    let mut ids = PeerRequestIds::new(0);
    for n in 0..5_000 {
        assert!(ids.insert(4 * n + 2));
    }
    assert!(!ids.insert(0));
    assert!(ids.insert(4 * 4_999));
}
