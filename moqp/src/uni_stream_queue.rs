use std::collections::{BTreeSet, HashMap};

use crate::{DataStreamId, RankInRequest, RequestId};

/// Publisher priority, then the order inside the request.
pub(crate) type StreamRank = (u8, RankInRequest);

/// Data streams that wait for something that only some of them can have: credit
/// of the peer, or room in our buffers. It holds IDs, never objects.
///
/// The queue has two levels. First the requests, by subscriber priority and by
/// the best publisher priority among their streams; then the streams inside each
/// request. Requests with equal priorities take turns: their Group IDs say
/// nothing about each other (5.1.2), and all of them should make progress.
#[derive(Debug, Default)]
pub(crate) struct UniStreamQueue {
    /// Subscriber priority, best publisher priority, turn.
    order: BTreeSet<(u8, u8, u64, RequestId)>,
    requests: HashMap<RequestId, WaitingStreams>,
    turns: u64,
}

/// Of one request.
#[derive(Debug)]
struct WaitingStreams {
    subscriber: u8,
    turn: u64,
    streams: BTreeSet<(StreamRank, DataStreamId)>,
}

impl UniStreamQueue {
    /// `subscriber` counts for all streams of the request.
    pub(crate) fn push(
        &mut self,
        request_id: RequestId,
        subscriber: u8,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) {
        let turn = self.next_turn();
        self.requests
            .entry(request_id)
            .or_insert_with(|| WaitingStreams {
                subscriber,
                turn,
                streams: BTreeSet::new(),
            });
        self.change(request_id, |waiting| {
            waiting.streams.insert((rank, data_stream_id));
        });
    }

    /// `false`: the stream does not wait.
    pub(crate) fn remove(
        &mut self,
        request_id: RequestId,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) -> bool {
        self.change(request_id, |waiting| {
            waiting.streams.remove(&(rank, data_stream_id))
        })
        .unwrap_or(false)
    }

    /// Moves one entry, however many streams wait.
    pub(crate) fn set_subscriber_priority(&mut self, request_id: RequestId, subscriber: u8) {
        self.change(request_id, |waiting| waiting.subscriber = subscriber);
    }

    /// The subscriber priority, the rank and the names of the next stream.
    pub(crate) fn peek(&self) -> Option<(u8, StreamRank, RequestId, DataStreamId)> {
        let request_id = self.order.first()?.3;
        let waiting = self.requests.get(&request_id)?;
        let (rank, data_stream_id) = *waiting.streams.first()?;
        Some((waiting.subscriber, rank, request_id, data_stream_id))
    }

    pub(crate) fn pop(&mut self) -> Option<(RequestId, DataStreamId)> {
        let request_id = self.order.first()?.3;
        let turn = self.next_turn();
        let (_, data_stream_id) = self.change(request_id, |waiting| {
            waiting.turn = turn;
            waiting.streams.pop_first()
        })??;
        Some((request_id, data_stream_id))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let streams = self.requests.values().map(|waiting| waiting.streams.len());
        streams.sum()
    }

    fn next_turn(&mut self) -> u64 {
        self.turns += 1;
        self.turns
    }

    /// Keeps `order` up to date.
    fn change<T>(
        &mut self,
        request_id: RequestId,
        change: impl FnOnce(&mut WaitingStreams) -> T,
    ) -> Option<T> {
        let waiting = self.requests.get_mut(&request_id)?;
        let entry = |waiting: &WaitingStreams| {
            let ((publisher, _), _) = *waiting.streams.first()?;
            Some((waiting.subscriber, publisher, waiting.turn, request_id))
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
                self.requests.remove(&request_id);
            }
        }
        Some(result)
    }
}
