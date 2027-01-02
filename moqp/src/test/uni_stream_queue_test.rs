use super::moq_session_test_common::Choices;
use crate::RequestId;
use crate::object::DataStreamId;
use crate::transport::RankInRequest;
use crate::uni_stream_queue::{StreamRank, UniStreamQueue};

use RequestId::Local;

fn rank(publisher: u8, group: u64, subgroup: u64) -> StreamRank {
    let rank = RankInRequest {
        fill_in_other_order: false,
        group,
        from_subscription: true,
        subgroup,
    };
    (publisher, rank)
}

fn all(queue: &mut UniStreamQueue) -> Vec<(u64, u64)> {
    let next = std::iter::from_fn(|| queue.pop());
    next.map(|(request_id, stream)| match request_id {
        Local(id) => (id, stream.0),
        RequestId::Peer(id) => panic!("{id}"),
    })
    .collect()
}

/// Of (request, subscriber priority, rank); the streams are numbered.
fn queue(streams: &[(u64, u8, StreamRank)]) -> UniStreamQueue {
    let mut queue = UniStreamQueue::default();
    for (stream, (request, subscriber, rank)) in (0..).zip(streams) {
        queue.push(
            (Local(*request), None),
            *subscriber,
            *rank,
            DataStreamId::new(stream),
        );
    }
    queue
}

#[test]
fn priorities_come_first() {
    let mut queue = queue(&[
        (0, 5, rank(0, 0, 0)),
        (1, 4, rank(9, 9, 0)),
        (1, 4, rank(8, 9, 1)),
        (1, 4, rank(8, 9, 0)),
        (2, 4, rank(8, 0, 0)),
    ]);
    // Request 1 has taken its turn when request 2 has the same priorities.
    assert_eq!(all(&mut queue), [(1, 3), (2, 4), (1, 2), (1, 1), (0, 0)]);
}

/// However many streams the others have, and whatever their groups are.
#[test]
fn equal_requests_take_turns() {
    let same = |request, group| (request, 5, rank(5, group, 0));
    let mut queue = queue(&[
        same(0, 0),
        same(0, 1),
        same(0, 2),
        same(0, 3),
        same(1, 100),
        same(1, 99),
    ]);
    let expected = [(0, 0), (1, 5), (0, 1), (1, 4), (0, 2), (0, 3)];
    assert_eq!(all(&mut queue), expected);
}

#[test]
fn a_new_subscriber_priority() {
    let mut queue = queue(&[
        (0, 5, rank(5, 0, 0)),
        (1, 6, rank(5, 0, 0)),
        (1, 6, rank(5, 1, 0)),
    ]);
    queue.set_subscriber_priority((Local(1), None), 4);
    queue.set_subscriber_priority((Local(7), None), 0); // It has nothing here.
    let next = queue.peek().map(|(subscriber, _, id, _)| (subscriber, id));
    assert_eq!(next, Some((4, Local(1))));
    assert_eq!(all(&mut queue), [(1, 1), (1, 2), (0, 0)]);
}

/// Against a list that is searched from end to end.
#[test]
fn the_queue_matches_a_simple_one() {
    let mut choices = Choices::random(7);
    let mut queue = UniStreamQueue::default();
    let mut list = Vec::<(u8, StreamRank, u64, u64)>::new();
    let mut subscribers = [3u8; 4];
    for stream in 0..20_000 {
        let request = choices.next(4) as u64;
        let subscriber = &mut subscribers[request as usize];
        match choices.next(6) {
            0 | 1 if list.len() < 50 => {
                let rank = rank(choices.next(3) as u8, choices.next(3) as u64, stream);
                list.push((*subscriber, rank, request, stream));
                queue.push(
                    (Local(request), None),
                    *subscriber,
                    rank,
                    DataStreamId::new(stream),
                );
            }
            2 => {
                *subscriber = choices.next(3) as u8;
                for entry in list.iter_mut().filter(|entry| entry.2 == request) {
                    entry.0 = *subscriber;
                }
                queue.set_subscriber_priority((Local(request), None), *subscriber);
            }
            3 if !list.is_empty() => {
                let (_, rank, request, stream) = list.remove(choices.next(list.len()));
                let stream = DataStreamId::new(stream);
                assert!(queue.remove((Local(request), None), rank, stream));
                assert!(!queue.remove((Local(request), None), rank, stream));
            }
            _ => {
                let popped = queue.pop();
                assert_eq!(popped.is_none(), list.is_empty());
                let Some((Local(request), stream)) = popped else {
                    continue;
                };
                let place = list.iter().position(|entry| entry.3 == stream.0);
                let (subscriber, rank, of, _) = list.remove(place.unwrap());
                assert_eq!(of, request);
                for other in &list {
                    let key = |subscriber, rank: StreamRank| (subscriber, rank.0);
                    assert!(key(subscriber, rank) <= key(other.0, other.1));
                    assert!(other.2 != request || rank < other.1);
                }
            }
        }
        assert_eq!(queue.len(), list.len());
    }
}
