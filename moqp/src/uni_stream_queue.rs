//! The order in which streams with data get what is scarce (section 5.1).

use std::collections::{BTreeSet, HashMap};

use crate::RequestId;
use crate::object::DataStreamId;
use crate::transport::RankInRequest;

/// Publisher priority, then the order inside the request.
pub(crate) type StreamRank = (u8, RankInRequest);

/// Data streams that wait for something that only some of them can have: credit
/// of the peer, or room in our buffers. It holds IDs, never objects.
///
/// The queue has two levels. First the lanes, by subscriber priority and by the
/// best publisher priority among their streams; then the streams inside each
/// lane. Lanes with equal priorities take turns: the Group IDs of two requests say
/// nothing about each other (5.1.2), and all of them should make progress.
#[derive(Debug, Default)]
pub(crate) struct UniStreamQueue {
    /// Subscriber priority, best publisher priority, turn.
    order: BTreeSet<(u8, u8, u64, Lane)>,
    lanes: HashMap<Lane, WaitingStreams>,
    turns: u64,
}

/// A request, or a fill with a subscriber priority of its own.
pub(crate) type Lane = (RequestId, Option<DataStreamId>);

/// Of one lane.
#[derive(Debug)]
struct WaitingStreams {
    subscriber: u8,
    turn: u64,
    streams: BTreeSet<(StreamRank, DataStreamId)>,
}

impl UniStreamQueue {
    /// `subscriber` counts for all streams of the lane.
    pub(crate) fn push(
        &mut self,
        lane: Lane,
        subscriber: u8,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) {
        let turn = self.next_turn();
        self.lanes.entry(lane).or_insert_with(|| WaitingStreams {
            subscriber,
            turn,
            streams: BTreeSet::new(),
        });
        self.change(lane, |waiting| {
            waiting.streams.insert((rank, data_stream_id));
        });
    }

    /// `false`: the stream does not wait.
    pub(crate) fn remove(
        &mut self,
        lane: Lane,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) -> bool {
        self.change(lane, |waiting| {
            waiting.streams.remove(&(rank, data_stream_id))
        })
        .unwrap_or(false)
    }

    /// Moves one entry, however many streams wait.
    pub(crate) fn set_subscriber_priority(&mut self, lane: Lane, subscriber: u8) {
        self.change(lane, |waiting| waiting.subscriber = subscriber);
    }

    /// The subscriber priority, the rank and the names of the next stream.
    pub(crate) fn peek(&self) -> Option<(u8, StreamRank, RequestId, DataStreamId)> {
        let lane = self.order.first()?.3;
        let waiting = self.lanes.get(&lane)?;
        let (rank, data_stream_id) = *waiting.streams.first()?;
        Some((waiting.subscriber, rank, lane.0, data_stream_id))
    }

    pub(crate) fn pop(&mut self) -> Option<(RequestId, DataStreamId)> {
        self.pop_if(|_| true)
    }

    /// The next stream of a lane that may have it.
    pub(crate) fn pop_if(
        &mut self,
        may_have: impl Fn(Lane) -> bool,
    ) -> Option<(RequestId, DataStreamId)> {
        let mut lanes = self.order.iter().map(|entry| entry.3);
        let lane = lanes.find(|lane| may_have(*lane))?;
        let turn = self.next_turn();
        let (_, data_stream_id) = self.change(lane, |waiting| {
            waiting.turn = turn;
            waiting.streams.pop_first()
        })??;
        Some((lane.0, data_stream_id))
    }

    /// The first stream of one lane.
    pub(crate) fn first_of(&self, lane: Lane) -> Option<(StreamRank, DataStreamId)> {
        self.lanes.get(&lane)?.streams.first().copied()
    }

    /// The lane keeps its turn: it has more than it would get by that.
    pub(crate) fn pop_first_of(&mut self, lane: Lane) -> bool {
        let popped = self.change(lane, |waiting| waiting.streams.pop_first());
        popped.flatten().is_some()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let streams = self.lanes.values().map(|waiting| waiting.streams.len());
        streams.sum()
    }

    fn next_turn(&mut self) -> u64 {
        self.turns += 1;
        self.turns
    }

    /// Keeps `order` up to date.
    fn change<T>(
        &mut self,
        lane: Lane,
        change: impl FnOnce(&mut WaitingStreams) -> T,
    ) -> Option<T> {
        let waiting = self.lanes.get_mut(&lane)?;
        let entry = |waiting: &WaitingStreams| {
            let ((publisher, _), _) = *waiting.streams.first()?;
            Some((waiting.subscriber, publisher, waiting.turn, lane))
        };
        if let Some(old) = entry(waiting) {
            self.order.remove(&old);
        }
        let result = change(waiting);
        match entry(waiting) {
            Some(new) => {
                self.order.insert(new);
            }
            None => {
                self.lanes.remove(&lane);
            }
        }
        Some(result)
    }
}
