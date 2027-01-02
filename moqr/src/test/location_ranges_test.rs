//! Ranges of locations against a plain set of them.

use std::collections::BTreeSet;

use moqp::parameter::GroupOrder;
use moqp::track::AbsoluteLocation;
use rstest::rstest;

use super::Random;
use crate::location_ranges::{
    END, FetchCursor, LocationRanges, end_of_group, first_in, last_in, next, previous, range,
};

fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

#[test]
fn neighbours_cross_the_groups() {
    assert_eq!(next(at(1, 2)), Some(at(1, 3)));
    assert_eq!(next(end_of_group(1)), Some(at(2, 0)));
    assert_eq!(next(END), None);
    assert_eq!(previous(at(1, 2)), Some(at(1, 1)));
    assert_eq!(previous(at(2, 0)), Some(end_of_group(1)));
    assert_eq!(previous(at(0, 0)), None);
}

#[test]
fn ranges_that_touch_become_one() {
    let mut ranges = LocationRanges::default();
    ranges.insert(at(1, 5), end_of_group(1));
    ranges.insert(at(3, 0), at(3, 4));
    ranges.insert(at(5, 0), at(4, 0)); // Backwards: nothing.
    assert_eq!(ranges.len(), 2);
    ranges.insert(at(2, 0), end_of_group(2));
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges.find(at(2, 7)), Some(range(at(1, 5), at(3, 4))));
    assert_eq!(ranges.find(at(1, 4)), None);
    assert_eq!(ranges.next_start(at(0, 0)), Some(at(1, 5)));
    assert_eq!(ranges.next_start(at(1, 5)), None);
    assert_eq!(ranges.last_before(at(9, 0)), Some(at(3, 4)));
    assert_eq!(ranges.last_before(at(2, 0)), Some(end_of_group(1)));
    ranges.insert(at(3, 5), END);
    assert_eq!(ranges.find(at(1, 5)), Some(range(at(1, 5), END)));
}

/// A small world: 4 groups with 4 objects each. The end of a group stands for the rest.
fn squeeze(object: u64) -> u64 {
    if object == 3 { u64::MAX } else { object }
}

#[test]
fn ranges_are_like_a_set() {
    let mut random = Random(1);
    for _ in 0..500 {
        let mut ranges = LocationRanges::default();
        let mut set = BTreeSet::<(u64, u64)>::new();
        let world: Vec<_> = (0..4)
            .flat_map(|group| (0..4).map(move |object| (group, object)))
            .collect();
        for _ in 0..random.below(6) {
            let ends = [random.below(16), random.below(16)];
            let (from, to) = (world[ends[0] as usize], world[ends[1] as usize]);
            // Object 2 and the end do not touch.
            let start = at(from.0, squeeze(from.1));
            ranges.insert(start, at(to.0, squeeze(to.1)));
            set.extend(world.iter().filter(|l| from <= **l && **l <= to));
        }
        for (group, object) in &world {
            let location = at(*group, squeeze(*object));
            let found = ranges.find(location);
            assert_eq!(found.is_some(), set.contains(&(*group, *object)));
            assert!(found.is_none_or(|found| found.contains(location)));
        }
    }
}

#[rstest]
#[case(GroupOrder::OldestFirst, &[(1, 2), (1, 3), (2, 0), (2, 1), (2, 2), (2, 3), (3, 0)])]
#[case(GroupOrder::NewestFirst, &[(3, 0), (2, 0), (2, 1), (2, 2), (2, 3), (1, 2), (1, 3)])]
fn a_cursor_goes_in_the_order_of_the_fetch(
    #[case] order: GroupOrder,
    #[case] expected: &[(u64, u64)],
) {
    let all = range(at(1, 2), at(3, 0));
    let mut cursor = FetchCursor::new(all, order);
    let mut visited = Vec::new();
    while let Some(location) = cursor.next() {
        assert!(cursor.is_ahead(location));
        let short = location.object.min(3);
        visited.push((location.group, short));
        assert!(visited.len() < 20);
        if short == 3 {
            cursor.pass_range(range(location, end_of_group(location.group)));
        } else {
            cursor.pass(location);
        }
        assert!(!cursor.is_ahead(location));
    }
    assert_eq!(visited, expected);
    let (first, last) = (expected[0], expected[expected.len() - 1]);
    assert_eq!(first_in(all, order), at(first.0, first.1));
    let end = last_in(all, order);
    assert_eq!((end.group, end.object.min(3)), last);
}

/// Each location is passed or left out, exactly once.
#[test]
fn a_cursor_knows_what_it_leaves_out() {
    let world: Vec<_> = (0..4)
        .flat_map(|group| (0..4).map(move |object| at(group, squeeze(object))))
        .collect();
    let mut random = Random(3);
    for step in 0..2000 {
        let ends = [random.below(16) as usize, random.below(16) as usize];
        let all = range(world[ends[0].min(ends[1])], world[ends[0].max(ends[1])]);
        let order = [GroupOrder::OldestFirst, GroupOrder::NewestFirst][step % 2];
        let mut cursor = FetchCursor::new(all, order);
        let mut objects = world
            .iter()
            .filter(|l| all.contains(**l))
            .copied()
            .collect::<Vec<_>>();
        if order == GroupOrder::NewestFirst {
            objects.sort_by_key(|at| (std::cmp::Reverse(at.group), at.object));
        }
        objects.retain(|_| random.is_one_in(3));
        let mut seen = Vec::new();
        for next in objects.iter().copied().map(Some).chain([None]) {
            for gap in cursor.gaps_before(next) {
                seen.extend(world.iter().filter(|l| gap.contains(**l)));
            }
            if let Some(object) = next {
                seen.push(object);
                cursor.pass(object);
            }
        }
        seen.sort();
        let expected: Vec<_> = world
            .iter()
            .filter(|l| all.contains(**l))
            .copied()
            .collect();
        assert_eq!(seen, expected, "{all:?} {order:?} {objects:?}");
    }
}

/// Group IDs may be times, so nobody can visit them one by one.
#[test]
fn a_cursor_passes_many_groups_at_once() {
    let mut cursor = FetchCursor::new(range(at(0, 5), at(1 << 60, 7)), GroupOrder::NewestFirst);
    assert_eq!(cursor.next(), Some(at(1 << 60, 0)));
    cursor.pass_range(range(at(2, 1), END));
    assert_eq!(cursor.next(), Some(at(2, 0)));
    cursor.pass(at(2, 0));
    assert_eq!(cursor.next(), Some(at(2, 1)));
    cursor.pass_range(range(at(2, 1), END));
    assert_eq!(cursor.next(), Some(at(1, 0)));
    cursor.pass_range(range(at(0, 3), end_of_group(1)));
    assert_eq!(cursor.next(), None);
}
