//! Data streams and datagrams. The bytes are written by hand from the drafts.

use bytes::{Bytes, BytesMut};

use super::{code, hex, is_api_error};
use crate::code::SessionCloseErrorCode;
use crate::codec::*;
use crate::error::ParseError;
use crate::framer::*;
use crate::message::Setup;
use crate::object::{BeginSubgroupOptions, ObjectHeader, ObjectStatus, SubgroupIdFormat};
use crate::parameter::GroupOrder;
use crate::track::AbsoluteLocation;
use crate::{Error, Version};

const VIOLATION: SessionCloseErrorCode = SessionCloseErrorCode::PROTOCOL_VIOLATION;
/// For one object.
const MAX_PROPERTIES: usize = 64 << 10;
use Version::{Draft18, Draft22};

/// Everything on the stream, with the pieces of a payload joined.
pub(super) fn decode(
    version: Version,
    order: GroupOrder,
    parts: impl IntoIterator<Item = Bytes>,
) -> Result<Vec<ObjectStreamItem>, ParseError> {
    let mut codec = MoQObjectStreamCodec::new(version, MAX_PROPERTIES);
    let mut items = Vec::new();
    for part in parts {
        codec.push(part);
        while let Some(item) = codec.poll_item()? {
            match (items.last_mut(), item) {
                (Some(ObjectStreamItem::Payload(last)), ObjectStreamItem::Payload(more)) => {
                    *last = [&last[..], &more[..]].concat().into();
                }
                (_, item) => items.push(item),
            }
            if items.len() == 1 {
                codec.set_group_order(order);
            }
        }
    }
    codec.finish()?;
    Ok(items)
}

fn decode_hex(version: Version, stream: &str) -> Result<Vec<ObjectStreamItem>, ParseError> {
    decode(version, GroupOrder::OldestFirst, [hex(stream)])
}

fn object(
    group: u64,
    subgroup: Option<u64>,
    id: u64,
    priority: Option<u8>,
    length: u64,
) -> ObjectStreamItem {
    let mut header = ObjectHeader::new(group, id);
    header.subgroup = subgroup;
    header.priority = priority;
    ObjectStreamItem::Object { header, length }
}

fn payload(text: &'static str) -> ObjectStreamItem {
    ObjectStreamItem::Payload(text.into())
}

fn end(kind: EndOfRange, group: u64, object: u64) -> ObjectStreamItem {
    let end = AbsoluteLocation::new(group, object);
    ObjectStreamItem::EndOfRange { kind, end }
}

/// The items as our encoder writes them.
pub(super) fn encode(
    version: Version,
    order: GroupOrder,
    items: &[ObjectStreamItem],
) -> Result<Bytes, Error> {
    let mut buf = BytesMut::new();
    let mut writer = match items[0] {
        ObjectStreamItem::Header(StreamHeader::Subgroup(header)) => {
            MoQObjectStreamWriter::subgroup(&mut buf, version, header)
        }
        ObjectStreamItem::Header(StreamHeader::Fetch { request_id }) => {
            MoQObjectStreamWriter::fetch(&mut buf, version, request_id, order)
        }
        _ => panic!("no object stream"),
    };
    for item in &items[1..] {
        match item {
            ObjectStreamItem::Header(_) => panic!("two headers"),
            ObjectStreamItem::Object { header, length } => {
                writer.write_object(&mut buf, header, *length)?;
            }
            ObjectStreamItem::Payload(payload) => buf.extend_from_slice(payload),
            ObjectStreamItem::EndOfRange { kind, end } => {
                writer.write_end_of_range(&mut buf, *kind, *end)?;
            }
        }
    }
    Ok(buf.freeze())
}

/// Both ways, and with a cut at every byte.
fn check(version: Version, order: GroupOrder, stream: &str, items: &[ObjectStreamItem]) {
    let bytes = hex(stream);
    assert_eq!(encode(version, order, items).unwrap(), bytes);
    for cut in 0..=bytes.len() {
        let parts = [bytes.slice(..cut), bytes.slice(cut..)];
        assert_eq!(decode(version, order, parts).unwrap(), items, "{cut}");
    }
    let single = (0..bytes.len()).map(|i| bytes.slice(i..i + 1));
    assert_eq!(decode(version, order, single).unwrap(), items);
}

fn subgroup_header() -> SubgroupHeader {
    SubgroupHeader {
        track_alias: 2,
        group: 0,
        subgroup: SubgroupIdFormat::Present(0),
        priority: Some(0),
        options: BeginSubgroupOptions::default(),
        has_extensions: false,
    }
}

#[test]
fn subgroup_example_of_the_draft() {
    // Section 11.6 of draft 18.
    let items = [
        ObjectStreamItem::Header(StreamHeader::Subgroup(subgroup_header())),
        object(0, Some(0), 0, Some(0), 4),
        payload("abcd"),
        object(0, Some(0), 1, Some(0), 4),
        payload("efgh"),
    ];
    for &version in Version::ALL {
        let stream = "14 02 00 00 00  00 04 'abcd  00 04 'efgh";
        check(version, GroupOrder::OldestFirst, stream, &items);
    }
}

#[test]
fn subgroup_with_properties_and_status() {
    let header = SubgroupHeader {
        track_alias: 300,
        group: 7,
        subgroup: SubgroupIdFormat::FirstObject,
        priority: None,
        options: BeginSubgroupOptions {
            contains_last_in_group: true,
            begins_with_first_object: true,
        },
        has_extensions: true,
    };
    let mut first = ObjectHeader::new(7, 5).with_subgroup(5);
    let mut second = first.clone();
    first.extensions = hex("3E 02");
    second.id = 9;
    second.status = ObjectStatus::EndOfGroup;
    let items = [
        ObjectStreamItem::Header(StreamHeader::Subgroup(header)),
        ObjectStreamItem::Object {
            header: first,
            length: 1,
        },
        payload("x"),
        ObjectStreamItem::Object {
            header: second,
            length: 0,
        },
    ];
    for &version in Version::ALL {
        // 9 is 5 + 3 + 1.
        let stream = "7B 812C 07  05 02 3E 02 01 'x  03 00 00 03";
        check(version, GroupOrder::OldestFirst, stream, &items);
    }
}

#[test]
fn stream_types() {
    let enough = "01 02 03 04 05";
    for stream_type in 0u64..=0xFF {
        let mut stream = BytesMut::new();
        crate::varint::write_varint(&mut stream, stream_type);
        stream.extend_from_slice(&hex(enough));
        let mut codec = MoQObjectStreamCodec::new(Draft22, MAX_PROPERTIES);
        codec.push(stream.freeze());
        // 0b0XX1XXXX, and the subgroup ID mode is not 3.
        let subgroup = stream_type & 0x90 == 0x10 && stream_type & 0x06 != 0x06;
        match codec.poll_item() {
            Ok(Some(ObjectStreamItem::Header(StreamHeader::Subgroup(_)))) => assert!(subgroup),
            Ok(Some(ObjectStreamItem::Header(StreamHeader::Fetch { request_id: 1 }))) => {
                assert_eq!(stream_type, 5);
            }
            Err(error) => {
                assert_eq!(code(error), VIOLATION);
                assert!(!subgroup && stream_type != 5, "{stream_type:#x}");
            }
            other => panic!("{other:?}"),
        }
    }

    // SETUP is left as it is, for the control codec.
    let mut codec = MoQObjectStreamCodec::new(Draft22, MAX_PROPERTIES);
    codec.push(hex("AF00 0000"));
    let setup = ObjectStreamItem::Header(StreamHeader::Setup);
    assert_eq!(codec.poll_item(), Ok(Some(setup)));
    assert_eq!(codec.poll_item(), Ok(None));
    let mut control = MoQControlCodec::new();
    control.push(codec.into_buffered());
    let frame = control.poll_frame(Draft22, StreamContext::None).unwrap();
    assert_eq!(frame, Some(Frame::Setup(Setup::default())));
}

#[test]
fn every_subgroup_header_goes_round() {
    for bits in 0u8..32 {
        let on = |bit: u8| bits & bit != 0;
        for subgroup in [
            SubgroupIdFormat::Zero,
            SubgroupIdFormat::FirstObject,
            SubgroupIdFormat::Present(9),
        ] {
            let header = SubgroupHeader {
                track_alias: 1,
                group: 2,
                subgroup,
                priority: on(1).then_some(3),
                options: BeginSubgroupOptions {
                    contains_last_in_group: on(2),
                    begins_with_first_object: on(4),
                },
                has_extensions: on(8),
            };
            let items = [ObjectStreamItem::Header(StreamHeader::Subgroup(header))];
            let bytes = encode(Draft22, GroupOrder::OldestFirst, &items).unwrap();
            let decoded = decode(Draft22, GroupOrder::OldestFirst, [bytes]);
            assert_eq!(decoded.unwrap(), items);
        }
    }
}

#[test]
fn padding() {
    let mut stream = BytesMut::new();
    write_padding_stream(&mut stream, 5);
    // 0x132B3E28 needs 29 bits: 5 bytes.
    assert_eq!(stream, hex("F0132B3E28 0000000000"));
    let items = decode(Draft22, GroupOrder::OldestFirst, [stream.freeze()]);
    let header = ObjectStreamItem::Header(StreamHeader::Padding);
    assert_eq!(items.unwrap(), [header]);

    let mut datagram = BytesMut::new();
    write_padding_datagram(&mut datagram, 3);
    assert_eq!(datagram, hex("F0132B3E29 000000"));
    assert_eq!(parse_datagram(&datagram.freeze()), Ok(Datagram::Padding));
}

#[test]
fn bad_subgroup_objects() {
    for &version in Version::ALL {
        for (stream, reason) in [
            // Type 0x10: subgroup 0, priority present, no properties.
            ("10 01 00 00  00 00 01", "unknown status 1"),
            ("10 01 00 00  00 00 809D", "reserved status"),
            ("11 01 00 00  00 02 02 00 00 03", "properties and a status"),
            ("11 01 00 00  00 01 02 00 00", "properties are cut off"),
            (
                "10 01 00 00  FFFFFFFFFFFFFFFFFF 01 'a 00 01 'b",
                "ID over 2^64 - 1 by the 1",
            ),
            (
                "10 01 00 00  01 01 'a FFFFFFFFFFFFFFFFFF 01 'b",
                "ID over 2^64 - 1 by the delta",
            ),
            ("10 01 00 00  00 03 'ab", "FIN inside a payload"),
            ("10 01 00 00  00", "FIN inside an object header"),
            ("10 01", "FIN inside the stream header"),
            ("", "FIN without a header"),
        ] {
            let error = decode_hex(version, stream).expect_err(reason);
            assert_eq!(code(error), VIOLATION, "{reason}");
        }
    }
}

#[test]
fn properties_of_an_object_have_a_limit() {
    // The announced length is enough to refuse it.
    let mut codec = MoQObjectStreamCodec::new(Draft22, MAX_PROPERTIES);
    codec.push(hex("11 01 00 00  00 C10001"));
    assert!(codec.poll_item().is_ok());
    let error = codec.poll_item().unwrap_err();
    assert_eq!(code(error), SessionCloseErrorCode::INTERNAL_ERROR);
}

fn fetch_header() -> ObjectStreamItem {
    ObjectStreamItem::Header(StreamHeader::Fetch { request_id: 4 })
}

#[test]
fn fetch_response() {
    let with_properties = ObjectHeader::new(12, 9)
        .with_subgroup(4)
        .with_priority(8)
        .with_extensions(hex("3E 02"));
    let items = [
        fetch_header(),
        object(10, Some(3), 5, Some(7), 1),
        payload("a"),
        // Next object, same subgroup, group and priority.
        object(10, Some(3), 6, Some(7), 1),
        payload("b"),
        // Next subgroup, two objects on.
        object(10, Some(4), 8, Some(7), 0),
        // Another group and priority, and the ID after the last one.
        ObjectStreamItem::Object {
            header: with_properties,
            length: 1,
        },
        payload("c"),
        // A datagram. The group is next to the last one.
        object(13, None, 2, Some(8), 1),
        payload("d"),
        // The subgroup before the datagram still counts.
        object(13, Some(4), 3, Some(8), 1),
        payload("e"),
        object(13, Some(0), 4, Some(8), 1),
        payload("f"),
    ];
    let stream = "05 04
        1F 0A 03 05 07 01 'a
        01 01 'b
        06 02 00
        39 01 08 02 3E 02 01 'c
        4C 00 02 01 'd
        01 01 'e
        00 01 'f";
    for &version in Version::ALL {
        check(version, GroupOrder::OldestFirst, stream, &items);
    }
}

#[test]
fn fetch_response_in_descending_order() {
    let items = [
        fetch_header(),
        object(10, Some(0), 5, Some(7), 0),
        object(7, Some(0), 1, Some(7), 0),
    ];
    for &version in Version::ALL {
        // 7 is 10 - (2 + 1).
        let stream = "05 04  1C 0A 05 07 00  0C 02 01 00";
        check(version, GroupOrder::NewestFirst, stream, &items);

        // The order may also be set before the header arrives.
        let mut codec = MoQObjectStreamCodec::new(version, MAX_PROPERTIES);
        codec.set_group_order(GroupOrder::NewestFirst);
        codec.push(hex(stream));
        for item in &items {
            assert_eq!(codec.poll_item().unwrap().as_ref(), Some(item));
        }
    }
}

#[test]
fn fetch_response_with_ranges() {
    let items = [
        fetch_header(),
        end(EndOfRange::Unknown, 1, 4),
        object(1, Some(6), 5, Some(7), 0),
        end(EndOfRange::NonExistent, 2, 8),
        // Group and object follow the range, the rest the last object.
        object(2, Some(6), 9, Some(7), 0),
    ];
    let stream = "05 04  810C 01 04  13 06 07 00  808C 02 08  01 00";
    for &version in Version::ALL {
        check(version, GroupOrder::OldestFirst, stream, &items);
    }
    let timed_out = [fetch_header(), end(EndOfRange::TimedOut, 1, 4)];
    let stream = "05 04 820C 01 04";
    check(Draft22, GroupOrder::OldestFirst, stream, &timed_out);
    assert_eq!(code(decode_hex(Draft18, stream).unwrap_err()), VIOLATION);
    let error = encode(Draft18, GroupOrder::OldestFirst, &timed_out).unwrap_err();
    assert!(matches!(error, Error::NotSupported(_)));
}

#[test]
fn bad_fetch_objects() {
    use GroupOrder::{NewestFirst, OldestFirst};
    let first = "1F 05 00 05 07 00";
    let max = "FFFFFFFFFFFFFFFFFF";
    for &version in Version::ALL {
        for (order, objects, reason) in [
            (OldestFirst, "14 05 07 00".to_owned(), "first without group"),
            (OldestFirst, "18 05 07 00".to_owned(), "first without ID"),
            (
                OldestFirst,
                "0C 05 05 00".to_owned(),
                "first without priority",
            ),
            (
                OldestFirst,
                "1D 05 05 07 00".to_owned(),
                "first with prior subgroup",
            ),
            (
                OldestFirst,
                "1E 05 05 07 00".to_owned(),
                "first with prior subgroup + 1",
            ),
            (OldestFirst, "8080 05 05".to_owned(), "unknown range 0x80"),
            (OldestFirst, "8400 05 05".to_owned(), "unknown range 0x400"),
            (
                OldestFirst,
                "808C 01 01  1D 00 01 07 00".to_owned(),
                "prior subgroup after only a range",
            ),
            (
                OldestFirst,
                "808C 01 01  0C 00 01 00".to_owned(),
                "prior priority after only a range",
            ),
            (OldestFirst, format!("{first} 08 {max} 00"), "group + 1"),
            (
                OldestFirst,
                format!("{first} 08 FFFFFFFFFFFFFFFFFE 00"),
                "group too large",
            ),
            (NewestFirst, format!("{first} 08 05 00"), "group below 0"),
            (OldestFirst, format!("{first} 04 {max} 00"), "ID too large"),
            (
                OldestFirst,
                format!("1F 05 00 {max} 07 00  00 00"),
                "next ID too large",
            ),
            (
                OldestFirst,
                format!("1F 05 {max} 05 07 00  02 00"),
                "next subgroup too large",
            ),
        ] {
            let stream = hex(&format!("05 04 {objects}"));
            let error = decode(version, order, [stream]).expect_err(reason);
            assert_eq!(code(error), VIOLATION, "{reason}");
        }
        // The two low bits mean nothing in a datagram, not even at the start.
        let stream = "05 04  5D 05 05 07 00";
        let items = decode_hex(version, stream).unwrap();
        assert_eq!(items[1], object(5, None, 5, Some(7), 0));
    }
}

#[test]
fn the_writer_refuses_bad_objects_and_stays_usable() {
    let mut buf = BytesMut::new();
    let mut writer = MoQObjectStreamWriter::subgroup(&mut buf, Draft22, subgroup_header());
    let good = ObjectHeader::new(0, 5).with_subgroup(0).with_priority(0);
    writer.write_object(&mut buf, &good, 0).unwrap();
    let before = buf.clone();
    let change = |change: &dyn Fn(&mut ObjectHeader)| {
        let mut object = good.clone();
        object.id = 6;
        change(&mut object);
        object
    };
    for (object, length) in [
        (change(&|o| o.id = 5), 0),
        (change(&|o| o.id = 4), 0),
        (change(&|o| o.group = 1), 0),
        (change(&|o| o.subgroup = Some(1)), 0),
        (change(&|o| o.subgroup = None), 0),
        (change(&|o| o.priority = None), 0),
        (change(&|o| o.extensions = hex("02 00")), 0),
        (change(&|o| o.status = ObjectStatus::EndOfTrack), 1),
    ] {
        let error = writer.write_object(&mut buf, &object, length).unwrap_err();
        assert!(is_api_error(&error), "{object:?}");
        assert_eq!(buf, before);
    }
    let end = AbsoluteLocation::new(0, 9);
    assert!(
        writer
            .write_end_of_range(&mut buf, EndOfRange::Unknown, end)
            .is_err()
    );
    writer.write_object(&mut buf, &change(&|_| {}), 0).unwrap();
    assert_eq!(buf[before.len()..], hex("00 00 00"));

    let mut buf = BytesMut::new();
    let mut writer = MoQObjectStreamWriter::fetch(&mut buf, Draft22, 4, GroupOrder::NewestFirst);
    let first = change(&|o| {
        o.group = 5;
        o.id = 5;
    });
    writer.write_object(&mut buf, &first, 0).unwrap();
    let before = buf.clone();
    for object in [
        change(&|o| o.group = 6),
        change(&|o| {
            o.group = 5;
            o.id = 5;
        }),
        change(&|o| {
            o.group = 4;
            o.priority = None;
        }),
        change(&|o| {
            o.group = 4;
            o.status = ObjectStatus::EndOfGroup;
        }),
        // Fails only after other fields are written.
        change(&|o| {
            o.group = 4;
            o.extensions = hex("01 05");
        }),
    ] {
        assert!(writer.write_object(&mut buf, &object, 0).is_err());
        assert_eq!(buf, before);
    }
    let next = change(&|o| o.group = 4);
    writer.write_object(&mut buf, &next, 0).unwrap();
    assert_eq!(buf[before.len()..], hex("08 00 00"));
}

#[test]
fn datagrams() {
    let full = ObjectHeader::new(3, 9)
        .with_priority(7)
        .with_extensions(hex("3E 02"));
    let status = ObjectHeader::new(3, 9).with_status(ObjectStatus::EndOfTrack);
    for (header, last_in_group, payload, bytes) in [
        (ObjectHeader::new(3, 0), false, "ab", "0C 01 03 'ab"),
        (ObjectHeader::new(3, 0), true, "", "0E 01 03"),
        (full, true, "ab", "03 01 03 09 07 02 3E 02 'ab"),
        (status, false, "", "28 01 03 09 04"),
    ] {
        let mut buf = BytesMut::new();
        write_datagram(&mut buf, 1, &header, last_in_group, payload.as_bytes()).unwrap();
        assert_eq!(buf, hex(bytes));
        let expected = Datagram::Object {
            track_alias: 1,
            header,
            last_in_group,
            payload: payload.into(),
        };
        assert_eq!(parse_datagram(&buf.freeze()), Ok(expected));
    }
}

#[test]
fn bad_datagrams() {
    // Every type of one byte, with bytes that fit all of them.
    for datagram_type in 0u8..0x80 {
        let known = datagram_type & 0x50 == 0 && datagram_type & 0x22 != 0x22;
        let mut data = BytesMut::from(&[datagram_type, 1, 2][..]);
        if datagram_type & 0x04 == 0 {
            data.extend_from_slice(&[3]);
        }
        if datagram_type & 0x08 == 0 {
            data.extend_from_slice(&[4]);
        }
        if datagram_type & 0x01 != 0 {
            data.extend_from_slice(&[2, 2, 0]);
        }
        if datagram_type & 0x20 != 0 {
            data.extend_from_slice(&[0]);
        }
        let result = parse_datagram(&data.freeze());
        assert_eq!(result.is_ok(), known, "{datagram_type:#x} {result:?}");
    }
    for (datagram, reason) in [
        ("", "nothing"),
        ("8080 01 01", "type 0x80"),
        ("00 01 02 03", "no priority"),
        ("0D 01 02 00", "properties of length 0"),
        ("0D 01 02 05 02 00", "properties are cut off"),
        ("2D 01 02 02 02 00 03", "properties and a status"),
        ("2C 01 02 05", "unknown status"),
        ("2C 01 02 03 00", "status and a payload"),
    ] {
        let error = parse_datagram(&hex(datagram)).expect_err(reason);
        assert_eq!(code(error), VIOLATION, "{reason}");
    }
    let object = ObjectHeader::new(1, 1).with_extensions(hex("01 05"));
    let mut buf = BytesMut::new();
    assert!(write_datagram(&mut buf, 1, &object, false, b"").is_err());
    assert!(buf.is_empty());
}
