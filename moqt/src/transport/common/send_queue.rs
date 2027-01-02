//! Which stream may write next, and how important it is to the QUIC library.

use std::collections::{BTreeMap, BTreeSet};

use moqp::RequestId;
use moqp::transport::{RankInRequest, SendPriority, StreamId};

/// How important a stream is, without its place in its request. Smaller is sent
/// first.
type Level = (u8, u8, u8);

/// The streams of one request at one level. `None`: control messages and
/// requests.
type GroupId = (Level, Option<RequestId>);

/// Orders the streams of one group.
type Place = (Option<RankInRequest>, StreamId);

/// A more important level always goes first. Within a level, the requests share by
/// the number of bytes, and each sends its streams in order.
#[derive(Debug, Default)]
pub(in crate::transport) struct SendQueue {
    groups: BTreeMap<GroupId, Group>,
    /// Those that have something to write, by what they have sent.
    order: BTreeSet<(Level, u64, Option<RequestId>)>,
    /// Of each level: what the group had sent before that wrote last.
    marks: BTreeMap<Level, u64>,
}

#[derive(Debug, Default)]
struct Group {
    /// Bytes. Who had nothing to write for a while does not get them later, so it is
    /// not less than the mark when the group comes back.
    sent: u64,
    open: BTreeSet<Place>,
    /// Those of `open` that have something to write.
    ready: BTreeSet<Place>,
}

fn split(priority: &SendPriority) -> (GroupId, Option<RankInRequest>) {
    match *priority {
        SendPriority::Control => (((0, 0, 0), None), None),
        SendPriority::Data {
            subscriber,
            publisher,
            request,
            rank,
        } => (((2, subscriber, publisher), Some(request)), Some(rank)),
        _ => (((1, 0, 0), None), None),
    }
}

impl SendQueue {
    /// Of streams that `open` has not named, nothing is known.
    pub(in crate::transport) fn open(&mut self, stream_id: StreamId, priority: &SendPriority) {
        let (id, rank) = split(priority);
        let group = self.groups.entry(id).or_default();
        group.open.insert((rank, stream_id));
    }

    /// Not in the queue any more either.
    pub(in crate::transport) fn close(&mut self, stream_id: StreamId, priority: &SendPriority) {
        self.remove(stream_id, priority);
        let (id, rank) = split(priority);
        if let Some(group) = self.groups.get_mut(&id) {
            group.open.remove(&(rank, stream_id));
            if group.open.is_empty() {
                self.groups.remove(&id);
                let mut level = self.groups.range((id.0, None)..);
                if level.next().is_none_or(|(other, _)| other.0 != id.0) {
                    self.marks.remove(&id.0);
                }
            }
        }
    }

    /// The stream has something to write.
    pub(in crate::transport) fn push(&mut self, stream_id: StreamId, priority: &SendPriority) {
        let (id, rank) = split(priority);
        let (level, request) = id;
        let mark = self.marks.get(&level).copied().unwrap_or(0);
        let Some(group) = self.groups.get_mut(&id) else {
            return;
        };
        if group.ready.is_empty() {
            group.sent = group.sent.max(mark);
            self.order.insert((level, group.sent, request));
        }
        group.ready.insert((rank, stream_id));
    }

    /// It has nothing to write any more, or cannot now.
    pub(in crate::transport) fn remove(&mut self, stream_id: StreamId, priority: &SendPriority) {
        let (id, rank) = split(priority);
        if let Some(group) = self.groups.get_mut(&id)
            && group.ready.remove(&(rank, stream_id))
            && group.ready.is_empty()
        {
            self.order.remove(&(id.0, group.sent, id.1));
        }
    }

    /// The most important one. It stays in the queue.
    pub(in crate::transport) fn first(&self) -> Option<StreamId> {
        let (level, _, request) = self.order.first()?;
        let group = self.groups.get(&(*level, *request))?;
        group.ready.first().map(|(_, stream_id)| *stream_id)
    }

    /// A stream has written so much. Then it is the turn of the others.
    pub(in crate::transport) fn on_written(&mut self, priority: &SendPriority, bytes: usize) {
        let ((level, request), _) = split(priority);
        if let Some(group) = self.groups.get_mut(&(level, request)) {
            let is_ready = self.order.remove(&(level, group.sent, request));
            self.marks.insert(level, group.sent);
            group.sent += bytes as u64;
            if is_ready {
                self.order.insert((level, group.sent, request));
            }
        }
    }

    /// The priorities of the QUIC library, for the streams of one group. A higher
    /// number is sent first, and equal ones take turns. So the first streams of all
    /// requests at a level are equal, the second ones too, and so on.
    pub(in crate::transport) fn numbers(
        &self,
        priority: &SendPriority,
    ) -> impl Iterator<Item = (StreamId, i32)> {
        let (id, _) = split(priority);
        let streams = self.groups.get(&id).into_iter().flat_map(|g| &g.open);
        streams.enumerate().map(move |(index, (_, stream_id))| {
            let number = match id.0 {
                (0, ..) => 1,
                (1, ..) => 0,
                (_, subscriber, publisher) => {
                    let level = i32::from(u16::from_be_bytes([subscriber, publisher]));
                    let index = i32::try_from(index).unwrap_or(i32::MAX).min(0x7fff);
                    -1 - (level << 15 | index)
                }
            };
            (*stream_id, number)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(subscriber: u8, publisher: u8, request: u64, group: u64) -> SendPriority {
        SendPriority::Data {
            subscriber,
            publisher,
            request: RequestId::Local(request),
            rank: RankInRequest::new(false, group, true, 0),
        }
    }

    /// Opens them in this order, with the IDs 0, 1, ..., and all want to write.
    fn queue(priorities: &[SendPriority]) -> SendQueue {
        let mut queue = SendQueue::default();
        for (id, priority) in (0..).zip(priorities) {
            queue.open(StreamId::Local(id), priority);
            queue.push(StreamId::Local(id), priority);
        }
        queue
    }

    /// Takes the first one, which writes everything.
    fn drain(queue: &mut SendQueue, priorities: &[SendPriority]) -> Vec<u64> {
        let mut order = Vec::new();
        while let Some(StreamId::Local(id)) = queue.first() {
            let priority = &priorities[usize::try_from(id).unwrap()];
            queue.on_written(priority, 100);
            queue.close(StreamId::Local(id), priority);
            order.push(id);
        }
        assert!(queue.groups.is_empty() && queue.order.is_empty() && queue.marks.is_empty());
        order
    }

    #[test]
    fn important_ones_go_first() {
        let priorities = [
            data(1, 0, 0, 0),
            data(0, 1, 1, 0),
            data(0, 0, 2, 5),
            data(0, 0, 2, 4),
            SendPriority::Request,
            SendPriority::Control,
        ];
        let mut queue = queue(&priorities);
        assert_eq!(drain(&mut queue, &priorities), [5, 4, 3, 2, 1, 0]);
    }

    #[test]
    fn equal_requests_share_by_bytes() {
        let priorities = [data(0, 0, 0, 0), data(0, 0, 1, 0)];
        let mut queue = queue(&priorities);
        // The first one writes a little each time, the second one much.
        let mut sent = [0, 0];
        for _ in 0..1000 {
            let Some(StreamId::Local(id)) = queue.first() else {
                panic!("nothing in the queue");
            };
            let id = usize::try_from(id).unwrap();
            let bytes = [4, 1000][id];
            queue.on_written(&priorities[id], bytes);
            sent[id] += bytes;
        }
        assert!(sent[0].abs_diff(sent[1]) <= 1000, "{sent:?}");
    }

    /// Who was silent has not saved anything up.
    #[test]
    fn a_request_that_comes_back_gets_its_share_only() {
        let priorities = [data(0, 0, 0, 0), data(0, 0, 1, 0), data(0, 0, 2, 0)];
        let mut queue = queue(&priorities);
        queue.remove(StreamId::Local(1), &priorities[1]);
        for _ in 0..100 {
            let first = queue.first().unwrap();
            let id = if first == StreamId::Local(0) { 0 } else { 2 };
            queue.on_written(&priorities[id], 100);
        }
        queue.push(StreamId::Local(1), &priorities[1]);
        let mut turns = [0; 3];
        for _ in 0..30 {
            let Some(StreamId::Local(id)) = queue.first() else {
                panic!("nothing in the queue");
            };
            let id = usize::try_from(id).unwrap();
            queue.on_written(&priorities[id], 100);
            turns[id] += 1;
        }
        assert!(
            turns.iter().all(|turns| (9..=11).contains(turns)),
            "{turns:?}"
        );
    }

    /// It happens whenever the network can take no more.
    #[test]
    fn nobody_loses_a_turn_when_all_are_blocked() {
        let priorities = [data(0, 0, 0, 0), data(0, 0, 1, 0), data(0, 0, 2, 0)];
        let mut queue = queue(&priorities);
        let mut turns = [0; 3];
        for _ in 0..30 {
            let Some(StreamId::Local(first)) = queue.first() else {
                panic!("nothing in the queue");
            };
            let first = usize::try_from(first).unwrap();
            queue.on_written(&priorities[first], 100);
            turns[first] += 1;
            for (id, priority) in (0..).zip(&priorities) {
                queue.remove(StreamId::Local(id), priority);
            }
            for (id, priority) in (0..).zip(&priorities) {
                queue.push(StreamId::Local(id), priority);
            }
        }
        assert_eq!(turns, [10, 10, 10]);
    }

    #[test]
    fn numbers_for_the_library_follow_the_order() {
        let priorities = [
            SendPriority::Control,
            SendPriority::Request,
            data(0, 0, 0, 1),
            data(0, 0, 0, 2),
            data(0, 0, 1, 7),
            data(0, 1, 2, 0),
            data(255, 255, 3, 0),
        ];
        let queue = queue(&priorities);
        let number = |id: usize| {
            let mut numbers = queue.numbers(&priorities[id]);
            let stream_id = StreamId::Local(id as u64);
            numbers.find(|(id, _)| *id == stream_id).unwrap().1
        };
        assert!(number(0) > number(1) && number(1) > number(2));
        assert!(number(2) > number(3) && number(3) > number(5));
        assert_eq!(number(2), number(4)); // The first streams of equal requests.
        assert!(number(5) > number(6));
    }

    /// The last level with very many streams does not go past the end.
    #[test]
    fn numbers_do_not_overflow() {
        let priorities: Vec<_> = (0..40_000).map(|group| data(255, 255, 0, group)).collect();
        let queue = queue(&priorities);
        let last = queue.numbers(&priorities[0]).last();
        assert_eq!(last, Some((StreamId::Local(39_999), i32::MIN)));
    }
}
