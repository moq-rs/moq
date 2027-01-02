use bytes::Bytes;

use super::{hex, is_api_error};
use crate::filter::{RangeFilter, RangeFilterType, RangeFilters};
use crate::object::ObjectHeader;
use crate::property;
use crate::property::{Extensions, PropertyValue, encode_properties};

/// Properties that no draft has.
const LEVEL: u64 = 0x100;
const TILE: u64 = 0x102;

fn filters(filters: &[RangeFilter]) -> RangeFilters {
    RangeFilters::try_from(filters).unwrap()
}

fn raw(filter_type: RangeFilterType, value: &str) -> RangeFilter {
    RangeFilter::new(filter_type, hex(value))
}

fn properties(properties: &[(u64, u64)]) -> Extensions {
    let properties = properties.iter();
    encode_properties(properties.map(|(key, value)| (*key, PropertyValue::Integer(*value))))
        .unwrap()
}

fn object(id: u64) -> ObjectHeader {
    ObjectHeader::new(7, id).with_subgroup(0)
}

fn with_properties(values: &[(u64, u64)]) -> ObjectHeader {
    let mut header = object(0);
    header.extensions = properties(values);
    header
}

#[test]
fn ranges_have_the_encoding_of_the_draft() {
    // The example of 8.6.
    let filter = RangeFilter::object_id(0, [3..=5, 10..=15]).unwrap();
    assert_eq!(filter, raw(RangeFilterType::ObjectId, "00 03 02 05 05"));
    // The last one may be open-ended.
    let filter = RangeFilter::subgroup(9, [2..=2, 4..=u64::MAX]).unwrap();
    assert_eq!(filter, raw(RangeFilterType::Subgroup, "09 02 00 02"));
    let filter = RangeFilter::priority(1, [0..=127, 200..=255]).unwrap();
    assert_eq!(filter, raw(RangeFilterType::Priority, "01 00 7F 49 37"));
    let filter = RangeFilter::object_property(1, 0x3C, [5..=6]).unwrap();
    assert_eq!(filter, raw(RangeFilterType::ObjectProperty, "01 3C 05 01"));
    let filter = RangeFilter::track_property(255, 0x0E, [0..=0]).unwrap();
    assert_eq!(filter, raw(RangeFilterType::TrackProperty, "FF 0E 00 00"));
    let filter = RangeFilter::remove(RangeFilterType::Priority);
    assert_eq!(filter, raw(RangeFilterType::Priority, ""));
}

#[test]
fn ranges_are_sorted_and_joined() {
    let ranges = [10..=12, 3..=5, 13..=20, 4..=4, 5..=6];
    let filter = RangeFilter::object_id(0, ranges).unwrap();
    assert_eq!(filter, RangeFilter::object_id(0, [3..=6, 10..=20]).unwrap());
    assert_eq!(filters(&[filter]).range_count(), 2);
    let everything = RangeFilter::object_id(0, [5..=u64::MAX, 0..=9, 7..=8]).unwrap();
    assert_eq!(everything.value, hex("00 00"));
}

#[test]
fn a_filter_needs_a_range_and_a_property_with_a_number() {
    #[allow(clippy::reversed_empty_ranges)]
    let empty = 5..=4;
    for filter in [
        RangeFilter::object_id(0, []),
        RangeFilter::subgroup(0, [empty]),
        RangeFilter::object_property(0, 0x0B, [1..=2]),
        RangeFilter::track_property(0, 1, [1..=2]),
    ] {
        assert!(is_api_error(&filter.unwrap_err()));
    }
}

#[test]
fn values_that_the_draft_does_not_allow_are_refused() {
    use RangeFilterType::*;
    let max = "FF FF FF FF FF FF FF FF FF";
    let cases = [
        (ObjectId, "00"),               // no range
        (ObjectId, "00 C0"),            // half a number
        (ObjectId, "00 01 02 C0"),      // here too
        (ObjectProperty, "00"),         // no property
        (ObjectProperty, "00 3C"),      // no range
        (ObjectProperty, "00 3D 01"),   // the property holds bytes
        (TrackProperty, "00 0B 01 01"), // and so does this one
        (Priority, "00 81 00"),         // 256
        (Priority, "00 80 FF 01"),      // 255 to 256
        (Priority, "00 01 80 FF"),      // 1 to 256
    ];
    for (filter_type, value) in cases {
        let error = RangeFilters::try_from(&[raw(filter_type, value)][..]);
        assert!(is_api_error(&error.unwrap_err()), "{filter_type:?} {value}");
    }
    // Deltas that go too far: in an end, and in a start.
    for value in [format!("00 01 {max}"), format!("00 01 01 {max}")] {
        let error = RangeFilters::try_from(&[raw(ObjectId, &value)][..]);
        assert!(is_api_error(&error.unwrap_err()), "{value}");
    }
    // The largest number itself is fine, but not as a priority.
    let filter = filters(&[raw(ObjectId, &format!("00 00 {max}"))]);
    assert!(filter.passes_object(&object(u64::MAX), None));
    let priority = raw(Priority, &format!("00 00 {max}"));
    assert!(RangeFilters::try_from(&[priority][..]).is_err());
}

#[test]
fn without_filters_everything_passes() {
    let none = RangeFilters::default();
    assert!(none.is_empty());
    assert_eq!(none.range_count(), 0);
    assert!(none.passes_object(&ObjectHeader::new(0, 0), None));
    assert_eq!(none.for_track(&Bytes::new()), Some(none));
}

#[test]
fn ranges_include_both_ends() {
    let filter = filters(&[RangeFilter::object_id(0, [3..=5, 10..=u64::MAX]).unwrap()]);
    let passing = (0..=12).filter(|id| filter.passes_object(&object(*id), None));
    assert_eq!(passing.collect::<Vec<_>>(), [3, 4, 5, 10, 11, 12]);
    assert!(filter.passes_object(&object(u64::MAX), None));
}

#[test]
fn a_datagram_has_no_subgroup() {
    let filter = filters(&[RangeFilter::subgroup(0, [0..=u64::MAX]).unwrap()]);
    assert!(filter.passes_object(&object(1), None));
    assert!(!filter.passes_object(&ObjectHeader::new(7, 1), None));
}

#[test]
fn an_object_without_a_priority_has_that_of_its_track() {
    let filter =
        |priority: u8| filters(&[RangeFilter::priority(0, [priority..=priority]).unwrap()]);
    let mut header = object(0);
    assert!(filter(128).passes_object(&header, None));
    assert!(filter(9).passes_object(&header, Some(9)));
    assert!(!filter(128).passes_object(&header, Some(9)));
    header.priority = Some(200);
    assert!(filter(200).passes_object(&header, Some(9)));
    assert!(!filter(9).passes_object(&header, Some(9)));
}

#[test]
fn a_property_may_stand_anywhere() {
    let filter = filters(&[RangeFilter::object_property(0, LEVEL, [2..=3]).unwrap()]);
    let passes = |header: &ObjectHeader| filter.passes_object(header, None);
    assert!(passes(&with_properties(&[(TILE, 9), (LEVEL, 3)])));
    assert!(!passes(&with_properties(&[(LEVEL, 4)])));
    assert!(!passes(&with_properties(&[(TILE, 2)])));
    assert!(!passes(&object(0)));
    // Several values: one of them is enough.
    assert!(passes(&with_properties(&[(LEVEL, 4), (LEVEL, 2)])));

    let inside = |value: u64| {
        let inner = properties(&[(LEVEL, value)]);
        let mut header = object(0);
        header.extensions = encode_properties([
            (LEVEL, PropertyValue::Integer(9)),
            (property::IMMUTABLE_PROPERTIES, PropertyValue::Bytes(inner)),
        ])
        .unwrap();
        header
    };
    assert!(passes(&inside(2)));
    assert!(!passes(&inside(1)));

    // Whatever comes with an object, it is no reason to panic.
    let mut broken = object(0);
    broken.extensions = hex("0B 05 01");
    assert!(!passes(&broken));
}

/// AND within a set, OR between them.
#[test]
fn sets_are_alternatives() {
    let filter = filters(&[
        RangeFilter::object_id(0, [0..=0]).unwrap(),
        RangeFilter::object_id(3, [0..=9]).unwrap(),
        RangeFilter::object_property(3, LEVEL, [1..=1]).unwrap(),
        RangeFilter::object_property(3, TILE, [5..=5]).unwrap(),
    ]);
    let passes = |id, values: &[(u64, u64)]| {
        let mut header = with_properties(values);
        header.id = id;
        filter.passes_object(&header, None)
    };
    assert!(passes(0, &[]));
    assert!(!passes(1, &[]));
    assert!(!passes(1, &[(LEVEL, 1)]));
    assert!(!passes(1, &[(TILE, 5)]));
    assert!(passes(1, &[(LEVEL, 1), (TILE, 5)]));
    assert!(!passes(10, &[(LEVEL, 1), (TILE, 5)]));
}

#[test]
fn no_filter_may_be_there_twice() {
    let id = |set| RangeFilter::object_id(set, [1..=1]).unwrap();
    let level = |set| RangeFilter::object_property(set, LEVEL, [1..=1]).unwrap();
    let tile = |set| RangeFilter::object_property(set, TILE, [1..=1]).unwrap();
    let subgroup = |set| RangeFilter::subgroup(set, [1..=1]).unwrap();
    let remove = || RangeFilter::remove(RangeFilterType::ObjectId);
    let fine = [id(0), id(1), level(0), tile(0), level(1), subgroup(0)];
    assert_eq!(filters(&fine).range_count(), 6);
    for twice in [
        vec![id(0), subgroup(0), id(0)],
        vec![level(1), tile(1), level(1)],
        vec![remove(), remove()],
    ] {
        assert!(RangeFilters::try_from(&twice[..]).is_err());
    }
}

#[test]
fn an_update_replaces_all_filters_of_its_types() {
    let id = |set, last| RangeFilter::object_id(set, [0..=last]).unwrap();
    let subgroup = RangeFilter::subgroup(0, [0..=0]).unwrap();
    let mut filter = filters(&[id(0, 3), id(1, 5), subgroup.clone()]);

    filter.update(&[]).unwrap();
    assert_eq!(filter, filters(&[id(0, 3), id(1, 5), subgroup.clone()]));
    filter.update(&[id(2, 7)]).unwrap();
    assert_eq!(filter, filters(&[subgroup.clone(), id(2, 7)]));
    // It says what there is from now on, so a removal next to it changes nothing.
    let remove = |filter_type| RangeFilter::remove(filter_type);
    let ids = RangeFilterType::ObjectId;
    filter.update(&[id(0, 1), remove(ids)]).unwrap();
    assert_eq!(filter, filters(&[subgroup.clone(), id(0, 1)]));

    // A bad one changes nothing.
    let bad = raw(RangeFilterType::ObjectProperty, "00 01 01");
    assert!(filter.update(&[id(0, 9), bad]).is_err());
    assert_eq!(filter, filters(&[subgroup, id(0, 1)]));

    filter.update(&[remove(RangeFilterType::Subgroup)]).unwrap();
    assert_eq!(filter, filters(&[id(0, 1)]));
    filter.update(&[remove(ids)]).unwrap();
    assert!(filter.is_empty());
}

#[test]
fn the_properties_of_a_track_choose_the_sets() {
    let level = |set, value| RangeFilter::track_property(set, LEVEL, [value..=value]).unwrap();
    let id = |set, last| RangeFilter::object_id(set, [0..=last]).unwrap();
    let filter = filters(&[level(0, 1), id(0, 5), level(1, 2), id(1, 9)]);
    let of = |filter: &RangeFilters, value| filter.for_track(&properties(&[(LEVEL, value)]));
    assert_eq!(of(&filter, 1), Some(filters(&[id(0, 5)])));
    assert_eq!(of(&filter, 2), Some(filters(&[id(1, 9)])));
    assert_eq!(of(&filter, 3), None);
    assert_eq!(filter.for_track(&Bytes::new()), None);

    // A set that says nothing on the track takes every track.
    let filter = filters(&[level(0, 1), id(0, 5), id(1, 9)]);
    assert_eq!(of(&filter, 1), Some(filters(&[id(0, 5), id(1, 9)])));
    assert_eq!(of(&filter, 2), Some(filters(&[id(1, 9)])));

    // One that says nothing on objects takes every object, whatever the others say.
    let filter = filters(&[level(0, 1), id(1, 9)]);
    assert_eq!(of(&filter, 1), Some(RangeFilters::default()));
    assert_eq!(of(&filter, 2), Some(filters(&[id(1, 9)])));

    // Two properties in one set: the track needs both.
    let tile = RangeFilter::track_property(0, TILE, [7..=7]).unwrap();
    let filter = filters(&[level(0, 1), tile]);
    assert_eq!(of(&filter, 1), None);
    let both = properties(&[(LEVEL, 1), (TILE, 7)]);
    assert_eq!(filter.for_track(&both), Some(RangeFilters::default()));
}

/// Against the definition, on small numbers.
#[test]
fn all_combinations_agree_with_the_definition() {
    // Which of the four conditions each of the two sets has.
    for shape in 0u32..256 {
        let mut parameters = Vec::new();
        for set in 0..2u8 {
            let base = u64::from(set);
            let has = |bit: u32| shape >> (u32::from(set) * 4 + bit) & 1 == 1;
            if has(0) {
                parameters.push(RangeFilter::object_id(set, [base..=base + 1]).unwrap());
            }
            if has(1) {
                parameters.push(RangeFilter::subgroup(set, [base..=base]).unwrap());
            }
            if has(2) {
                parameters.push(RangeFilter::object_property(set, LEVEL, [base..=base]).unwrap());
            }
            if has(3) {
                parameters.push(RangeFilter::track_property(set, TILE, [base..=base]).unwrap());
            }
        }
        let filter = filters(&parameters);
        for case in 0..3 * 2 * 2 * 2u64 {
            let (id, subgroup) = (case % 3, case / 3 % 2);
            let (level, tile) = (case / 6 % 2, case / 12);
            let mut header = with_properties(&[(LEVEL, level)]);
            (header.id, header.subgroup) = (id, Some(subgroup));
            let set_passes = |set: u8| {
                let base = u64::from(set);
                let has = |bit: u32| shape >> (u32::from(set) * 4 + bit) & 1 == 1;
                has(0) | has(1) | has(2) | has(3)
                    && (!has(0) || (base..=base + 1).contains(&id))
                    && (!has(1) || subgroup == base)
                    && (!has(2) || level == base)
                    && (!has(3) || tile == base)
            };
            let expected = shape == 0 || set_passes(0) || set_passes(1);
            let of_track = filter.for_track(&properties(&[(TILE, tile)]));
            let passes = of_track.is_some_and(|filter| filter.passes_object(&header, None));
            assert_eq!(passes, expected, "{shape:08b} {case}");
        }
    }
}
