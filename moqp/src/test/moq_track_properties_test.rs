use std::time::Duration;

use bytes::Bytes;

use super::{code, hex, is_api_error};
use crate::code::SessionCloseErrorCode;
use crate::parameter::GroupOrder;
use crate::property::check_properties;
use crate::property::{Properties, PropertyValue, TrackProperties, encode_properties};

const VIOLATION: SessionCloseErrorCode = SessionCloseErrorCode::PROTOCOL_VIOLATION;

fn integer(key: u64, value: u64) -> (u64, PropertyValue) {
    (key, PropertyValue::Integer(value))
}

#[test]
fn key_values_are_delta_coded_and_sorted() {
    let bytes = PropertyValue::Bytes(Bytes::from_static(b"xy"));
    let properties = [integer(0x3E, 1), (0x0B, bytes.clone()), integer(0x02, 500)];
    let encoded = encode_properties(properties).unwrap();
    assert_eq!(encoded, hex("02 81F4 09 02 'xy 33 01"));
    let decoded: Result<Vec<_>, _> = Properties::new(encoded).collect();
    assert_eq!(
        decoded.unwrap(),
        [integer(0x02, 500), (0x0B, bytes), integer(0x3E, 1)]
    );
}

#[test]
fn key_value_type_overflow() {
    // Type 2^64 - 2, then one more than fits.
    let error = check_properties(&hex("FFFFFFFFFFFFFFFFFE 00 02 00")).unwrap_err();
    assert_eq!(code(error), VIOLATION);
    assert!(check_properties(&hex("FFFFFFFFFFFFFFFFFE 00 01 00")).is_ok());
}

#[test]
fn key_value_length_limit() {
    let longest = PropertyValue::Bytes(vec![0; 65_535].into());
    let encoded = encode_properties([(1, longest)]).unwrap();
    assert!(check_properties(&encoded).is_ok());
    let too_long = hex(&format!("01 C10000 {}", "00".repeat(65_536)));
    assert_eq!(code(check_properties(&too_long).unwrap_err()), VIOLATION);

    let too_long = PropertyValue::Bytes(vec![0; 65_536].into());
    assert!(is_api_error(
        &encode_properties([(1, too_long)]).unwrap_err()
    ));
    assert!(is_api_error(
        &encode_properties([integer(1, 0)]).unwrap_err()
    ));
}

#[test]
fn properties_end_after_an_error() {
    let mut properties = Properties::new(hex("02 05 01 09 'ab"));
    assert_eq!(properties.next(), Some(Ok(integer(2, 5))));
    assert!(properties.next().unwrap().is_err());
    assert_eq!(properties.next(), None);
}

#[test]
fn track_properties() {
    // 0x02, 0x04, 0x06, 0x0B with 0x30 inside, 0x0E, 0x22.
    let extensions = hex("02 64 02 65 02 66 05 02 30 01 03 07 14 02");
    let track = TrackProperties::try_from(&extensions).unwrap();
    assert_eq!(
        track,
        TrackProperties {
            object_delivery_timeout: Some(Duration::from_millis(100)),
            max_cache_duration: Some(Duration::from_millis(101)),
            subgroup_delivery_timeout: Some(Duration::from_millis(102)),
            default_publisher_priority: Some(7),
            default_publisher_group_order: Some(GroupOrder::NewestFirst),
            dynamic_groups: Some(true),
            unknown_mandatory: None,
        }
    );
    // An unknown property is no error, unless it is mandatory.
    let track = TrackProperties::try_from(&hex("C03FFE 01 02 01")).unwrap();
    assert_eq!(track.unknown_mandatory, Some(0x4000));
}

#[test]
fn bad_track_properties() {
    // Priority 256, group order 0 and 3, dynamic groups 2: the session ends.
    for extensions in ["0E 8100", "22 00", "22 03", "30 02", "0B 03 0E 8100"] {
        let error = TrackProperties::parse(&hex(extensions)).unwrap_err();
        assert_eq!(code(error), VIOLATION, "{extensions}");
    }
    // The bytes behind the second IMMUTABLE_PROPERTIES are cut off, or have a bad value.
    for extensions in ["0B 00 00 00 01", "0B 00 00 00 03 8100"] {
        assert!(TrackProperties::parse(&hex(extensions)).is_err());
    }
    // Only the track is bad: nested twice, cut off, and there twice.
    for extensions in ["0B 02 0B 00", "0B 01 02", "0B 00 00 00"] {
        let result = TrackProperties::parse(&hex(extensions)).unwrap();
        assert!(result.is_err(), "{extensions}");
    }
}
