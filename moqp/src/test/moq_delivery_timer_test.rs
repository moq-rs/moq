use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::object::DeliveryTimeouts;
use crate::property;
use crate::property::{PropertyValue, encode_properties};

fn timeouts(object: Option<u64>, subgroup: Option<u64>) -> DeliveryTimeouts {
    DeliveryTimeouts {
        object: object.map(Duration::from_millis),
        subgroup: subgroup.map(Duration::from_millis),
    }
}

/// Of the two, the smaller one that is not 0.
#[test]
fn both_sides_set_timeouts() {
    let cases = [
        (None, None, None),
        (None, Some(0), None),
        (Some(0), Some(0), None),
        (Some(5), None, Some(5)),
        (None, Some(5), Some(5)),
        (Some(0), Some(5), Some(5)),
        (Some(5), Some(0), Some(5)),
        (Some(5), Some(6), Some(5)),
        (Some(7), Some(6), Some(6)),
    ];
    let now = Instant::now();
    let after = |millis: Option<u64>| Some(now + Duration::from_millis(millis?));
    for (publisher, subscriber, expected) in cases {
        let objects = timeouts(publisher, None).effective(timeouts(subscriber, None));
        assert_eq!(objects.object_deadline(now), after(expected));
        assert_eq!(objects.subgroup_deadline(now), None);
        assert_eq!(objects.datagram_deadline(now), after(expected));
        let subgroups = timeouts(None, publisher).effective(timeouts(None, subscriber));
        assert_eq!(subgroups.object_deadline(now), None);
        assert_eq!(subgroups.subgroup_deadline(now), after(expected));
        assert_eq!(subgroups.datagram_deadline(now), after(expected));
        let of_datagram = timeouts(publisher, subscriber);
        assert_eq!(of_datagram.datagram_deadline(now), after(expected));
    }
}

/// The clock cannot reach it.
#[test]
fn timeouts_that_are_too_large() {
    let timeouts = DeliveryTimeouts {
        object: Some(Duration::MAX),
        subgroup: Some(Duration::MAX),
    };
    let now = Instant::now();
    assert_eq!(timeouts.object_deadline(now), None);
    assert_eq!(timeouts.subgroup_deadline(now), None);
    assert_eq!(timeouts.datagram_deadline(now), None);
}

#[test]
fn timeouts_of_the_first_object() {
    const OBJECT: u64 = property::OBJECT_DELIVERY_TIMEOUT;
    const SUBGROUP: u64 = property::SUBGROUP_DELIVERY_TIMEOUT;
    let of = |properties: &[(u64, u64)]| {
        let integer = |&(key, value)| (key, PropertyValue::Integer(value));
        encode_properties(properties.iter().map(integer)).unwrap()
    };
    let result = |extensions: Bytes| {
        let mut result = timeouts(Some(10), Some(20));
        result.override_with(&extensions);
        result
    };
    assert_eq!(result(Bytes::new()), timeouts(Some(10), Some(20)));
    assert_eq!(result(of(&[(OBJECT, 30)])), timeouts(Some(30), Some(20)));
    assert_eq!(result(of(&[(SUBGROUP, 0)])), timeouts(Some(10), Some(0)));
    // Immutable ones count too, but not before the others.
    let immutable = PropertyValue::Bytes(of(&[(OBJECT, 1), (SUBGROUP, 2)]));
    let both = [
        (OBJECT, PropertyValue::Integer(3)),
        (property::IMMUTABLE_PROPERTIES, immutable),
    ];
    let both = encode_properties(both).unwrap();
    assert_eq!(result(both), timeouts(Some(3), Some(2)));
    // Not ours to judge.
    assert_eq!(
        result(Bytes::from_static(&[0xFF])),
        timeouts(Some(10), Some(20))
    );
}
