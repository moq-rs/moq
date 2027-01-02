//! How much of what the application writes may wait, and which stream may write next when little
//! room is left.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use crate::RequestId;
use crate::object::DataStreamId;
use crate::uni_stream_queue::{Lane, StreamRank, UniStreamQueue};

/// Room for what all streams together have not sent yet.
#[derive(Debug, Default)]
pub(super) struct SendRoom {
    pub(super) level: Level,
    pub(super) waiting: UniStreamQueue,
    /// The one that was unblocked although there is little room.
    pub(super) granted: Option<(RequestId, DataStreamId)>,
    /// The same for those that were because their lane has less than its share.
    pub(super) shared: BTreeMap<Lane, DataStreamId>,
    /// Lanes that may have become entitled to that.
    pub(super) to_check: BTreeSet<Lane>,
    /// Streams that are open and have data that the transport has not accepted yet.
    pub(super) busy: BTreeMap<Lane, usize>,
    /// One of them is not busy any more, so its lane may open another one.
    pub(super) may_open: bool,
}

impl SendRoom {
    pub(super) fn wait(
        &mut self,
        lane: Lane,
        subscriber: u8,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) {
        self.waiting.push(lane, subscriber, rank, data_stream_id);
        self.to_check.insert(lane);
    }

    /// The lane has less than before.
    pub(super) fn check_later(&mut self, lane: Lane) {
        if !self.waiting.is_empty() {
            self.to_check.insert(lane);
        }
    }

    /// A stream has data to send, or has it no more.
    pub(super) fn set_busy(&mut self, lane: Lane, was_busy: bool, is_busy: bool) {
        if is_busy && !was_busy {
            *self.busy.entry(lane).or_default() += 1;
        } else if was_busy && !is_busy {
            self.may_open = true;
            if let Entry::Occupied(mut entry) = self.busy.entry(lane) {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
    }

    /// The stream does not wait, or does not write any more.
    pub(super) fn leave(&mut self, lane: Lane, rank: StreamRank, data_stream_id: DataStreamId) {
        self.waiting.remove(lane, rank, data_stream_id);
        if self.granted == Some((lane.0, data_stream_id)) {
            self.granted = None;
        }
        if self.shared.get(&lane) == Some(&data_stream_id) {
            self.shared.remove(&lane);
        }
        self.check_later(lane);
    }

    /// But for `waiting`.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> usize {
        self.shared.len() + self.busy.len() + usize::from(self.granted.is_some())
    }
}

/// How much waits in our buffers and in the transport, of all streams that we write.
#[derive(Debug, Default)]
pub(super) struct UnsentBytes {
    total: usize,
    /// Without those that have none.
    lanes: BTreeMap<Lane, LaneBytes>,
}

#[derive(Debug)]
struct LaneBytes {
    bytes: usize,
    /// Of the most important stream that has been among them.
    first: StreamRank,
}

impl UnsentBytes {
    /// By lane.
    #[cfg(test)]
    pub(super) fn lanes(&self) -> BTreeMap<Lane, usize> {
        let lanes = self.lanes.iter();
        lanes.map(|(lane, it)| (*lane, it.bytes)).collect()
    }

    pub(super) fn total(&self) -> usize {
        self.total
    }

    pub(super) fn of(&self, lane: Lane) -> usize {
        self.lanes.get(&lane).map_or(0, |lane| lane.bytes)
    }

    /// Nothing of the lane comes before this stream.
    pub(super) fn is_first(&self, lane: Lane, rank: StreamRank) -> bool {
        self.lanes.get(&lane).is_none_or(|lane| rank <= lane.first)
    }

    pub(super) fn add(&mut self, lane: Lane, rank: StreamRank, bytes: usize) {
        if bytes > 0 {
            self.total += bytes;
            let lane = self.lanes.entry(lane);
            let lane = lane.or_insert(LaneBytes {
                bytes: 0,
                first: rank,
            });
            lane.bytes += bytes;
            lane.first = lane.first.min(rank);
        }
    }

    pub(super) fn remove(&mut self, lane: Lane, bytes: usize) {
        self.total -= bytes;
        if let Entry::Occupied(mut entry) = self.lanes.entry(lane) {
            entry.get_mut().bytes -= bytes;
            if entry.get().bytes == 0 {
                entry.remove();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Level {
    #[default]
    Open,
    /// More than half is in use. The rest is for the most important stream, and for lanes that
    /// have little.
    Reserve,
    /// Nobody gets anything.
    Full,
}

/// At this much, writing stops. The other half is for an application that has
/// not seen it yet.
pub(super) fn high_water(limit: usize) -> usize {
    (limit / 2).max(1)
}

/// At this much, it goes on.
pub(super) fn low_water(limit: usize) -> usize {
    limit / 4
}

/// While there is room, an item of any size fits. Otherwise a large one could
/// never be sent.
pub(super) fn fits(buffered: usize, additional: usize, limit: usize) -> bool {
    buffered < high_water(limit) || buffered.saturating_add(additional) <= limit
}
