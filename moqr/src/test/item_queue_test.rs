use std::time::Instant;

use bytes::Bytes;
use moqp::object::{DataStreamId, ObjectHeader, TrackItem};

use super::Random;
use crate::item_queue::ItemQueue;

const S: DataStreamId = DataStreamId::new(1);

fn payload(len: usize) -> TrackItem {
    TrackItem::ObjectPayload {
        data_stream_id: S,
        payload: Bytes::from(vec![0; len]),
    }
}

fn datagram(len: usize) -> TrackItem {
    TrackItem::Datagram {
        header: ObjectHeader::new(0, 0),
        payload: Bytes::from(vec![0; len]),
        last_in_group: false,
        at: Instant::now(),
    }
}

#[test]
fn a_queue_counts_what_is_in_it() {
    let mut queue = ItemQueue::default();
    assert!(queue.is_empty());
    assert_eq!((queue.bytes(), queue.pop()), (0, None));
    let (first, second) = (payload(10), datagram(1000));
    let third = TrackItem::EndOfSubgroup { data_stream_id: S };
    for (item, bytes) in [(&first, 74), (&second, 1138), (&third, 1202)] {
        queue.push(item.clone());
        assert_eq!(queue.bytes(), bytes);
    }
    assert!(!queue.is_empty());
    assert_eq!(queue.pop(), Some(first));
    assert_eq!(queue.bytes(), 1128);
    assert_eq!(queue.take(), [second, third]);
    assert_eq!((queue.bytes(), queue.pop()), (0, None));
    // It goes on from nothing.
    queue.push(payload(1));
    assert_eq!(queue.bytes(), 65);
}

#[test]
fn whatever_a_queue_has_seen_its_count_is_right() {
    let mut random = Random(0x1234_5678);
    let mut queue = ItemQueue::default();
    for _ in 0..10_000 {
        match random.below(20) {
            0 => drop(queue.take()),
            1..=8 => drop(queue.pop()),
            9..=14 => queue.push(payload(random.below(100) as usize)),
            _ => queue.push(datagram(random.below(100) as usize)),
        }
        assert_eq!(queue.bytes(), queue.counted_bytes());
    }
}
