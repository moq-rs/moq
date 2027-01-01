//! What waits for the application: one queue for each request, and the order of all of them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;

use crate::{DataStreamId, RequestId, ResetStreamErrorCode, StreamId, Timed, TrackData, TrackItem};

/// Data for the application, and which stream it came from.
#[derive(Debug)]
pub(super) struct QueuedData {
    pub(super) data: Timed<TrackData>,
    pub(super) stream_id: Option<StreamId>,
    pub(super) bytes: usize,
}

#[derive(Debug, Default)]
pub(super) struct DataQueues {
    queues: BTreeMap<RequestId, DataQueue>,
    /// Of the next item.
    number: u64,
    /// The first item of each request whose data the application takes.
    order: BTreeMap<u64, RequestId>,
    /// Requests that are to be reported. Maybe there is nothing to take any more.
    ready: BTreeSet<RequestId>,
}

#[derive(Debug, Default)]
struct DataQueue {
    /// With their numbers, which grow.
    items: VecDeque<(u64, QueuedData)>,
    bytes: usize,
    /// The application does not take it now.
    blocked: Option<BlockedStreams>,
    /// The request has ended, so this goes with the last item.
    is_last: bool,
    /// It is in `ready`.
    is_listed: bool,
}

/// What may be thrown away while the application has blocked a request.
#[derive(Debug, Default)]
struct BlockedStreams {
    /// Those in the queue that go on: how much they have there, and whether they are subgroups of
    /// which the application knows nothing.
    open: HashMap<DataStreamId, (usize, bool)>,
    /// Subgroups that have ended. The oldest one is first.
    ended: VecDeque<(DataStreamId, usize)>,
    ended_bytes: usize,
}

impl BlockedStreams {
    fn push(&mut self, queued: &QueuedData) {
        let item = &queued.data.message.item;
        let Some(data_stream_id) = item.data_stream_id() else {
            return;
        };
        let (bytes, is_unseen) = self.open.entry(data_stream_id).or_default();
        *bytes += queued.bytes;
        let has_ended = match item {
            TrackItem::BeginSubgroup { .. } => {
                *is_unseen = true;
                false
            }
            TrackItem::EndOfSubgroup { .. } => true,
            // Maybe of a FETCH, if it is one that the application knows.
            TrackItem::Reset { .. } => *is_unseen,
            _ => false,
        };
        if has_ended {
            self.ended_bytes += *bytes;
            self.ended.push_back((data_stream_id, *bytes));
        }
        if item.is_end_of_stream() {
            self.open.remove(&data_stream_id);
        }
    }

    fn give_up(&mut self, streams: &BTreeSet<DataStreamId>) {
        self.open.retain(|id, _| !streams.contains(id));
        self.ended.retain(|(id, bytes)| {
            let is_kept = !streams.contains(id);
            if !is_kept {
                self.ended_bytes -= bytes;
            }
            is_kept
        });
    }

    fn older_half(&self) -> BTreeSet<DataStreamId> {
        let mut bytes = 0;
        let is_older = |(_, of_stream): &&(DataStreamId, usize)| {
            let is_older = bytes < self.ended_bytes.div_ceil(2);
            bytes += of_stream;
            is_older
        };
        let older = self.ended.iter().take_while(is_older);
        older.map(|(id, _)| *id).collect()
    }
}

impl DataQueue {
    fn first(&self) -> Option<u64> {
        self.items.front().map(|(number, _)| *number)
    }

    fn list(&mut self, request_id: RequestId, ready: &mut BTreeSet<RequestId>) {
        if !std::mem::replace(&mut self.is_listed, true) {
            ready.insert(request_id);
        }
    }

    /// Throws away what is here of these streams. Returns how many bytes that was. The application
    /// is only told about those that it knows.
    fn give_up(&mut self, streams: &BTreeSet<DataStreamId>) -> usize {
        let before = self.bytes;
        let mut unseen = HashSet::new();
        let mut bytes = 0;
        self.items.retain_mut(|(_, queued)| {
            let item = &mut queued.data.message.item;
            let Some(data_stream_id) = item.data_stream_id().filter(|id| streams.contains(id))
            else {
                bytes += queued.bytes;
                return true;
            };
            match item {
                TrackItem::BeginSubgroup { .. } => {
                    unseen.insert(data_stream_id);
                    return false;
                }
                TrackItem::Reset { .. } if !unseen.contains(&data_stream_id) => {}
                TrackItem::EndOfSubgroup { .. } if !unseen.contains(&data_stream_id) => {
                    let code = ResetStreamErrorCode::CANCELLED;
                    *item = TrackItem::Reset {
                        data_stream_id,
                        code,
                    };
                }
                _ => return false,
            }
            bytes += queued.bytes;
            true
        });
        self.bytes = bytes;
        if let Some(blocked) = &mut self.blocked {
            blocked.give_up(streams);
        }
        before - bytes
    }
}

impl DataQueues {
    /// `is_open`: whether the request still is. The application gets the rest in any case.
    pub(super) fn push(
        &mut self,
        request_id: RequestId,
        queued: QueuedData,
        is_open: impl FnOnce() -> bool,
    ) {
        let queue = self.queues.entry(request_id).or_insert_with(|| DataQueue {
            is_last: !is_open(),
            ..DataQueue::default()
        });
        queue.bytes += queued.bytes;
        match &mut queue.blocked {
            Some(blocked) => blocked.push(&queued),
            None if queue.items.is_empty() => {
                self.order.insert(self.number, request_id);
                queue.list(request_id, &mut self.ready);
            }
            None => {}
        }
        queue.items.push_back((self.number, queued));
        self.number += 1;
    }

    /// The next item that the application takes, of any request.
    pub(super) fn pop(&mut self) -> Option<QueuedData> {
        let (_, request_id) = self.order.first_key_value()?;
        self.pop_of(*request_id)
    }

    /// The next item of one request, unless it is blocked.
    pub(super) fn pop_of(&mut self, request_id: RequestId) -> Option<QueuedData> {
        let queue = self.queues.get_mut(&request_id)?;
        if queue.blocked.is_some() {
            return None;
        }
        let (number, queued) = queue.items.pop_front()?;
        queue.bytes -= queued.bytes;
        self.order.remove(&number);
        if let Some(next) = queue.first() {
            self.order.insert(next, request_id);
        } else {
            self.remove_last(request_id);
        }
        Some(queued)
    }

    /// Once for each time that a request gets something to take.
    pub(super) fn pop_ready(&mut self) -> Option<RequestId> {
        while let Some(request_id) = self.ready.pop_first() {
            if let Some(queue) = self.queues.get_mut(&request_id) {
                queue.is_listed = false;
                if queue.blocked.is_none() && !queue.items.is_empty() {
                    return Some(request_id);
                }
            }
        }
        None
    }

    /// The request has ended, and now there is nothing left of it.
    fn remove_last(&mut self, request_id: RequestId) {
        let queue = self.queues.get(&request_id);
        if let Some(queue) = queue.filter(|queue| queue.is_last && queue.items.is_empty()) {
            if queue.is_listed {
                self.ready.remove(&request_id);
            }
            self.queues.remove(&request_id);
        }
    }

    /// Whether the application can take something.
    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Of one request, whether it is blocked or not.
    pub(super) fn bytes(&self, request_id: RequestId) -> usize {
        self.queues.get(&request_id).map_or(0, |queue| queue.bytes)
    }

    /// The request has ended. What is here can still be taken.
    pub(super) fn on_request_ended(&mut self, request_id: RequestId) {
        if let Some(queue) = self.queues.get_mut(&request_id) {
            queue.is_last = true;
            // Maybe its end was an event, not data.
            self.remove_last(request_id);
        }
    }

    /// The items of one request, which it does not have any more. It is not blocked after that.
    pub(super) fn take(&mut self, request_id: RequestId) -> Vec<QueuedData> {
        let Some(queue) = self.queues.get_mut(&request_id) else {
            return Vec::new();
        };
        if let Some(first) = queue.first() {
            self.order.remove(&first);
        }
        queue.bytes = 0;
        queue.blocked = None;
        let items = std::mem::take(&mut queue.items);
        self.remove_last(request_id);
        items.into_iter().map(|(_, queued)| queued).collect()
    }

    // --- Requests that the application has blocked

    pub(super) fn is_blocked(&self, request_id: RequestId) -> bool {
        let queue = self.queues.get(&request_id);
        queue.is_some_and(|queue| queue.blocked.is_some())
    }

    pub(super) fn blocked(&self) -> Vec<RequestId> {
        let blocked = self.queues.iter().filter(|(_, it)| it.blocked.is_some());
        blocked.map(|(request_id, _)| *request_id).collect()
    }

    /// What is here already waits too.
    pub(super) fn block(&mut self, request_id: RequestId) {
        let queue = self.queues.entry(request_id).or_default();
        if let Some(first) = queue.first() {
            self.order.remove(&first);
        }
        let mut blocked = BlockedStreams::default();
        for (_, queued) in &queue.items {
            blocked.push(queued);
        }
        queue.blocked = Some(blocked);
    }

    /// It goes behind all that waits already. Times never go back, so its data comes `now`. When an
    /// object arrived is in the object.
    pub(super) fn unblock(&mut self, request_id: RequestId, now: Instant) {
        let Some(queue) = self.queues.get_mut(&request_id) else {
            return;
        };
        if queue.blocked.take().is_none() {
            return;
        }
        for (number, queued) in &mut queue.items {
            queued.data.now = now;
            *number = self.number;
            self.number += 1;
        }
        if let Some(first) = queue.first() {
            self.order.insert(first, request_id);
            queue.list(request_id, &mut self.ready);
        } else {
            self.remove_last(request_id);
        }
    }

    /// Streams that have ended, of requests that are blocked: how many bytes they have here in all,
    /// and which request has the most of them.
    pub(super) fn ended(&self) -> (usize, Option<RequestId>) {
        let of_queue = |queue: &DataQueue| queue.blocked.as_ref().map(|it| it.ended_bytes);
        let ended = self.queues.iter();
        let ended = ended.filter_map(|(id, queue)| Some((*id, of_queue(queue)?)));
        let most = ended.clone().max_by_key(|(_, bytes)| *bytes);
        let bytes = ended.map(|(_, bytes)| bytes).sum();
        (bytes, most.map(|(request_id, _)| request_id))
    }

    /// The older half of what has ended.
    pub(super) fn older_half(&self, request_id: RequestId) -> BTreeSet<DataStreamId> {
        let blocked = self
            .queues
            .get(&request_id)
            .and_then(|it| it.blocked.as_ref());
        blocked.map(BlockedStreams::older_half).unwrap_or_default()
    }

    /// Throws away what is here of these streams, if the request is blocked. Returns how many bytes
    /// that was.
    pub(super) fn give_up(
        &mut self,
        request_id: RequestId,
        streams: &BTreeSet<DataStreamId>,
    ) -> usize {
        let queue = self.queues.get_mut(&request_id);
        queue
            .filter(|queue| queue.blocked.is_some())
            .map_or(0, |queue| queue.give_up(streams))
    }

    // --- For tests

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.queues.len()
    }

    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = &QueuedData> {
        let items = self.queues.values().flat_map(|queue| &queue.items);
        items.map(|(_, queued)| queued)
    }

    #[cfg(test)]
    pub(super) fn check(&self) {
        let mut order = BTreeMap::new();
        for (request_id, queue) in &self.queues {
            let bytes = queue.items.iter().map(|(_, queued)| queued.bytes);
            assert_eq!(queue.bytes, bytes.sum(), "{request_id:?}");
            assert!(queue.items.iter().is_sorted_by(|a, b| a.0 < b.0));
            assert!(!queue.is_last || !queue.items.is_empty(), "{request_id:?}");
            if let Some(blocked) = &queue.blocked {
                let ended = blocked.ended.iter().map(|(_, bytes)| bytes);
                assert_eq!(blocked.ended_bytes, ended.sum());
            } else if let Some(first) = queue.first() {
                order.insert(first, *request_id);
            }
        }
        assert_eq!(self.order, order);
        let listed = self.queues.iter().filter(|(_, queue)| queue.is_listed);
        assert!(listed.map(|(request_id, _)| request_id).eq(&self.ready));
    }
}
