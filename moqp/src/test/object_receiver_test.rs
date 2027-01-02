//! `ObjectReceiver`: whole objects from pieces, live ones and those of a fill or a FETCH.

use std::time::Instant;

use bytes::Bytes;
use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::{A, B, begin, end_of_subgroup, object, payload, track_ended};
use crate::code::ResetStreamErrorCode;
use crate::object::{
    ObjectHeader, ObjectOrigin, ObjectReceiver, ObjectStatus, ReceivedItem, ReceivedObject,
    TrackConsumer, TrackItem,
};
use crate::track::AbsoluteLocation;
use crate::{Error, MoQPublishError, RequestId};

const REQUEST: RequestId = RequestId::Local(0);

fn give(receiver: &mut ObjectReceiver, item: TrackItem) {
    receiver.consume(REQUEST, item).unwrap();
}

/// What has come, as text: objects as `live 1.0 text`.
fn read(receiver: &mut ObjectReceiver) -> Vec<String> {
    let text = |item| match item {
        ReceivedItem::Object(object) => {
            let origin = format!("{:?}", object.origin).to_lowercase();
            let payload = String::from_utf8_lossy(&object.payload).into_owned();
            let status = match object.header.status {
                ObjectStatus::Normal => payload,
                status => format!("{status:?}"),
            };
            format!(
                "{origin} {}.{} {status}",
                object.header.group, object.header.id
            )
        }
        ReceivedItem::TooLarge { header, length, .. } => {
            format!("too large {}.{}: {length}", header.group, header.id)
        }
        ReceivedItem::Other(TrackItem::Reset { code, .. }) => format!("reset {}", code.0),
        ReceivedItem::Other(TrackItem::PublishDone(_)) => "done".to_owned(),
        ReceivedItem::Other(TrackItem::EndOfUnknownRange { end, .. }) => {
            format!("unknown to {}.{}", end.group, end.object)
        }
        ReceivedItem::Other(item) => {
            let item = format!("{item:?}");
            item.split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        }
    };
    std::iter::from_fn(|| receiver.poll_read())
        .map(text)
        .collect()
}

#[test]
fn pieces_become_whole_objects() {
    let mut receiver = ObjectReceiver::default();
    let now = Instant::now();
    give(&mut receiver, begin(A, 1));
    give(&mut receiver, begin(B, 2));
    give(&mut receiver, object(A, 1, 0, 6, now));
    give(&mut receiver, payload(A, b"abc"));
    give(&mut receiver, object(B, 2, 0, 1, now));
    // The other stream does not disturb it.
    give(&mut receiver, payload(B, b"x"));
    give(&mut receiver, payload(A, b"def"));
    give(&mut receiver, object(A, 1, 1, 0, now));
    give(&mut receiver, end_of_subgroup(A));
    give(&mut receiver, end_of_subgroup(B));
    give(&mut receiver, track_ended());
    let expected = [
        "BeginSubgroup",
        "BeginSubgroup",
        "live 2.0 x",
        "live 1.0 abcdef",
        "live 1.1 ",
        "EndOfSubgroup",
        "EndOfSubgroup",
        "done",
    ];
    assert_eq!(read(&mut receiver), expected);
}

#[test]
fn an_object_keeps_its_header_and_its_time() {
    let mut receiver = ObjectReceiver::default();
    let at = Instant::now();
    let header = ObjectHeader::new(3, 4)
        .with_priority(7)
        .with_extensions(Bytes::from_static(b"\x02\x05"));
    give(
        &mut receiver,
        TrackItem::Datagram {
            header: header.clone(),
            payload: Bytes::from_static(b"d"),
            last_in_group: false,
            at,
        },
    );
    let expected = ReceivedObject {
        origin: ObjectOrigin::Live,
        data_stream_id: None,
        header,
        payload: Bytes::from_static(b"d"),
        at,
    };
    assert_eq!(receiver.poll_read(), Some(ReceivedItem::Object(expected)));
    assert_eq!(receiver.poll_read(), None);
}

#[test]
fn an_object_in_one_piece_is_not_copied() {
    let mut receiver = ObjectReceiver::default();
    let data = Bytes::from(vec![7; 100]);
    give(&mut receiver, begin(A, 0));
    give(&mut receiver, object(A, 0, 0, 100, Instant::now()));
    receiver.object_payload(REQUEST, A, data.clone()).unwrap();
    receiver.poll_read();
    let Some(ReceivedItem::Object(object)) = receiver.poll_read() else {
        panic!("no object");
    };
    assert_eq!(object.payload.as_ptr(), data.as_ptr());
}

#[test]
fn a_fill_and_the_live_objects_come_from_one_receiver() {
    let mut receiver = ObjectReceiver::default();
    let now = Instant::now();
    let fill = TrackItem::BeginFill {
        data_stream_id: B,
        update: None,
    };
    give(&mut receiver, fill);
    give(&mut receiver, begin(A, 5));
    give(&mut receiver, object(A, 5, 3, 1, now));
    give(&mut receiver, payload(A, b"n"));
    give(&mut receiver, object(B, 5, 2, 1, now));
    give(&mut receiver, payload(B, b"o"));
    receiver.end_of_fetch(REQUEST, B).unwrap();
    let expected = [
        "BeginFill",
        "BeginSubgroup",
        "live 5.3 n",
        "fill 5.2 o",
        "EndOfFetch",
    ];
    assert_eq!(read(&mut receiver), expected);
}

#[test]
fn a_fetch_also_tells_what_is_missing() {
    let mut receiver = ObjectReceiver::default();
    let last = ObjectHeader::new(1, 9).with_status(ObjectStatus::EndOfGroup);
    receiver.begin_fetch(REQUEST, A).unwrap();
    let end = AbsoluteLocation::new(1, 8);
    give(
        &mut receiver,
        TrackItem::EndOfUnknownRange {
            data_stream_id: A,
            end,
        },
    );
    let now = Instant::now();
    receiver
        .object(REQUEST, A, last, Bytes::new(), now)
        .unwrap();
    receiver.end_of_fetch(REQUEST, A).unwrap();
    let expected = [
        "BeginFetch",
        "unknown to 1.8",
        "fetch 1.9 EndOfGroup",
        "EndOfFetch",
    ];
    assert_eq!(read(&mut receiver), expected);
}

#[test]
fn a_reset_drops_the_object_that_is_not_complete() {
    // There is only room for one of them.
    let mut receiver = ObjectReceiver::new(200);
    for id in [A, B] {
        give(&mut receiver, begin(id, 0));
        give(&mut receiver, object(id, 0, 0, 200, Instant::now()));
        read(&mut receiver);
        give(&mut receiver, payload(id, &[1; 150]));
        assert_eq!(receiver.poll_read(), None);
        receiver
            .reset(REQUEST, id, ResetStreamErrorCode::DELIVERY_TIMEOUT)
            .unwrap();
        assert_eq!(read(&mut receiver), ["reset 2"]);
    }
}

#[test]
fn what_is_too_large_is_left_out() {
    let mut receiver = ObjectReceiver::new(100);
    let now = Instant::now();
    give(&mut receiver, begin(A, 0));
    give(&mut receiver, object(A, 0, 0, 101, now));
    give(&mut receiver, payload(A, &[1; 100]));
    assert_eq!(read(&mut receiver), ["BeginSubgroup"]);
    give(&mut receiver, payload(A, &[1; 1]));
    // The stream goes on.
    give(&mut receiver, object(A, 0, 1, 1, now));
    give(&mut receiver, payload(A, b"y"));
    assert_eq!(read(&mut receiver), ["too large 0.0: 101", "live 0.1 y"]);

    // Two that are small enough, but not together.
    give(&mut receiver, begin(B, 1));
    give(&mut receiver, object(A, 0, 2, 60, now));
    give(&mut receiver, object(B, 1, 0, 60, now));
    read(&mut receiver);
    give(&mut receiver, payload(A, &[b'a'; 59]));
    give(&mut receiver, payload(B, &[b'b'; 59]));
    give(&mut receiver, payload(B, b"b"));
    assert_eq!(read(&mut receiver), ["too large 1.0: 60"]);
    give(&mut receiver, payload(A, b"a"));
    let whole = format!("live 0.2 {}", "a".repeat(60));
    assert_eq!(read(&mut receiver), [whole]);
}

/// The limit counts the payload, in the same way for streams and datagrams. What is left out
/// comes with its length.
#[rstest]
fn the_limit_is_the_largest_payload(
    #[values(true, false)] is_datagram: bool,
    #[values(0, 1, 100)] limit: usize,
) {
    for length in [limit.saturating_sub(1), limit, limit + 1] {
        let mut receiver = ObjectReceiver::new(limit);
        let now = Instant::now();
        let text = "x".repeat(length);
        if is_datagram {
            let datagram = TrackItem::Datagram {
                header: ObjectHeader::new(3, 0),
                payload: text.clone().into(),
                last_in_group: false,
                at: now,
            };
            give(&mut receiver, datagram);
        } else {
            give(&mut receiver, begin(A, 3));
            assert_eq!(read(&mut receiver), ["BeginSubgroup"]);
            give(&mut receiver, object(A, 3, 0, length as u64, now));
            if length > 0 {
                give(&mut receiver, payload(A, text.as_bytes()));
            }
        }
        let expected = match length <= limit {
            true => format!("live 3.0 {text}"),
            false => format!("too large 3.0: {length}"),
        };
        assert_eq!(read(&mut receiver), [expected]);
    }
}

/// Whoever gets `TooFarBehind` has to read, so there is something to read. And whoever reads gets
/// everything in the end, whatever the limit is.
#[rstest]
fn there_is_always_something_to_read(#[values(0, 1, 63, 64, 65, 200)] limit: usize) {
    let mut receiver = ObjectReceiver::new(limit);
    let now = Instant::now();
    let mut items = Vec::new();
    for group in 0..4 {
        items.push(begin(A, group));
        items.push(object(A, group, 0, 0, now));
        items.push(object(A, group, 1, 70, now));
        items.extend((0..2).map(|_| payload(A, &[b'x'; 35])));
        items.push(TrackItem::Datagram {
            header: ObjectHeader::new(group, 2),
            payload: Bytes::from(vec![b'd'; 80]),
            last_in_group: false,
            at: now,
        });
        items.push(end_of_subgroup(A));
    }
    items.push(track_ended());
    let mut received = Vec::new();
    for item in items {
        while let Err(error) = receiver.consume(REQUEST, item.clone()) {
            assert_eq!(error, MoQPublishError::TooFarBehind.into());
            received.push(receiver.poll_read().expect("nothing to read"));
        }
    }
    received.extend(std::iter::from_fn(|| receiver.poll_read()));
    // For each group its begin, three objects, and its end.
    assert_eq!(received.len(), 4 * 5 + 1);
    let is_left_out = |item: &&ReceivedItem| matches!(item, ReceivedItem::TooLarge { .. });
    let expected = 4 * usize::from(limit < 70) + 4 * usize::from(limit < 80);
    assert_eq!(received.iter().filter(is_left_out).count(), expected);
}

#[test]
fn who_does_not_read_gets_no_more() {
    let mut receiver = ObjectReceiver::new(100);
    give(&mut receiver, begin(A, 0));
    give(&mut receiver, begin(B, 0));
    let result = receiver.consume(REQUEST, end_of_subgroup(A));
    assert_eq!(result, Err(MoQPublishError::TooFarBehind.into()));
    assert!(receiver.poll_read().is_some());
    give(&mut receiver, end_of_subgroup(A));
    assert_eq!(read(&mut receiver), ["BeginSubgroup", "EndOfSubgroup"]);
}

#[test]
fn pieces_out_of_order_are_errors() {
    let mut receiver = ObjectReceiver::default();
    let now = Instant::now();
    let result = receiver.consume(REQUEST, payload(A, b"x"));
    assert_eq!(result, Err(Error::UnknownId));
    give(&mut receiver, begin(A, 0));
    let mut fails = |item| is_api_error(&receiver.consume(REQUEST, item).unwrap_err());
    assert!(fails(payload(A, b"x")));
    receiver.consume(REQUEST, object(A, 0, 0, 2, now)).unwrap();
    let mut fails = |item| is_api_error(&receiver.consume(REQUEST, item).unwrap_err());
    assert!(fails(object(A, 0, 1, 2, now)));
    assert!(fails(payload(A, b"xyz")));
}
