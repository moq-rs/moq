//! What waits for the application: one queue for each request, and the order of all of them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;

use crate::code::ResetStreamErrorCode;
use crate::object::{DataStreamId, TrackItem};
use crate::transport::StreamId;
use crate::{RequestId, Timed, TrackData};

/// Data for the application, and which stream it came from.
#[derive(Debug)]
pub(super) struct QueuedData {
    pub(super) data: Timed<TrackData>,
    pub(super) stream_id: Option<StreamId>,
    pub(super) bytes: usize,
}

#[derive(Debug)]
pub(super) struct DataQueues {
    /// A request that has so much here is full, until half of it is gone.
    max_bytes: usize,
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
    is_blocked: bool,
    /// There is enough here for now.
    is_full: bool,
    /// While it is blocked or full.
    streams: Option<QueuedStreams>,
    /// The request has ended, so this goes with the last item.
    is_last: bool,
    /// It is in `ready`.
    is_listed: bool,
}

/// What may be thrown away when a request has too much here.
#[derive(Debug, Default)]
struct QueuedStreams {
    streams: HashMap<DataStreamId, QueuedStream>,
    /// Subgroups that have ended, by the number of their last item.
    ended: BTreeMap<u64, DataStreamId>,
    ended_bytes: usize,
}

#[derive(Debug, Default)]
struct QueuedStream {
    bytes: usize,
    /// A subgroup that the application knows nothing of.
    is_unseen: bool,
    has_ended: bool,
}

impl QueuedStreams {
    fn push(&mut self, number: u64, queued: &QueuedData) {
        let item = &queued.data.message.item;
        let Some(data_stream_id) = item.data_stream_id() else {
            return;
        };
        let stream = self.streams.entry(data_stream_id).or_default();
        stream.bytes += queued.bytes;
        match item {
            TrackItem::BeginSubgroup { .. } => stream.is_unseen = true,
            TrackItem::EndOfSubgroup { .. } => stream.has_ended = true,
            // Maybe of a FETCH, if it is one that the application knows.
            TrackItem::Reset { .. } => stream.has_ended = stream.is_unseen,
            _ => {}
        }
        if stream.has_ended {
            self.ended_bytes += stream.bytes;
            self.ended.insert(number, data_stream_id);
        } else if item.is_end_of_stream() {
            self.streams.remove(&data_stream_id);
        }
    }

    /// The application has taken this item, which was the first one.
    fn pop(&mut self, number: u64, queued: &QueuedData) {
        let item = &queued.data.message.item;
        let Some(data_stream_id) = item.data_stream_id() else {
            return;
        };
        let Some(stream) = self.streams.get_mut(&data_stream_id) else {
            return;
        };
        stream.bytes -= queued.bytes;
        stream.is_unseen = false;
        if stream.has_ended {
            self.ended_bytes -= queued.bytes;
        }
        if self.ended.remove(&number).is_some() {
            self.streams.remove(&data_stream_id);
        }
    }

    fn give_up(&mut self, streams: &BTreeSet<DataStreamId>) {
        for data_stream_id in streams {
            if let Some(stream) = self.streams.remove(data_stream_id)
                && stream.has_ended
            {
                self.ended_bytes -= stream.bytes;
            }
        }
        self.ended.retain(|_, id| !streams.contains(id));
    }

    fn older_half(&self) -> BTreeSet<DataStreamId> {
        let mut bytes = 0;
        let is_older = |id: &&DataStreamId| {
            let is_older = bytes < self.ended_bytes.div_ceil(2);
            bytes += self.streams.get(*id).map_or(0, |stream| stream.bytes);
            is_older
        };
        self.ended.values().take_while(is_older).copied().collect()
    }
}

impl DataQueue {
    fn first(&self) -> Option<u64> {
        self.items.front().map(|(number, _)| *number)
    }

    fn is_paused(&self) -> bool {
        self.is_blocked || self.is_full
    }

    /// After each change.
    fn update(&mut self, max_bytes: usize) {
        self.is_full = self.bytes > 0
            && if self.is_full {
                self.bytes > max_bytes / 2
            } else {
                self.bytes >= max_bytes
            };
        if !self.is_paused() {
            self.streams = None;
        } else if self.streams.is_none() {
            let mut streams = QueuedStreams::default();
            for (number, queued) in &self.items {
                streams.push(*number, queued);
            }
            self.streams = Some(streams);
        }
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
        if let Some(queued) = &mut self.streams {
            queued.give_up(streams);
        }
        before - bytes
    }
}

impl DataQueues {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            queues: BTreeMap::new(),
            number: 0,
            order: BTreeMap::new(),
            ready: BTreeSet::new(),
        }
    }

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
        if !queue.is_blocked && queue.items.is_empty() {
            self.order.insert(self.number, request_id);
            queue.list(request_id, &mut self.ready);
        }
        if let Some(streams) = &mut queue.streams {
            streams.push(self.number, &queued);
        }
        queue.items.push_back((self.number, queued));
        queue.update(self.max_bytes);
        self.number += 1;
    }

    /// The request that has the next item for the application.
    pub(super) fn first(&self) -> Option<RequestId> {
        let (_, request_id) = self.order.first_key_value()?;
        Some(*request_id)
    }

    /// The next item of one request, unless it is blocked.
    pub(super) fn pop(&mut self, request_id: RequestId) -> Option<QueuedData> {
        let queue = self.queues.get_mut(&request_id)?;
        if queue.is_blocked {
            return None;
        }
        let (number, queued) = queue.items.pop_front()?;
        queue.bytes -= queued.bytes;
        if let Some(streams) = &mut queue.streams {
            streams.pop(number, &queued);
        }
        queue.update(self.max_bytes);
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
                if !queue.is_blocked && !queue.items.is_empty() {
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
        let items = std::mem::take(&mut queue.items);
        queue.bytes = 0;
        queue.is_blocked = false;
        queue.update(self.max_bytes);
        self.remove_last(request_id);
        items.into_iter().map(|(_, queued)| queued).collect()
    }

    // --- Requests that the application has blocked

    pub(super) fn is_blocked(&self, request_id: RequestId) -> bool {
        let queue = self.queues.get(&request_id);
        queue.is_some_and(|queue| queue.is_blocked)
    }

    /// Nothing more may come for it now: it is blocked, or there is enough here.
    pub(super) fn is_paused(&self, request_id: RequestId) -> bool {
        let queue = self.queues.get(&request_id);
        queue.is_some_and(DataQueue::is_paused)
    }

    pub(super) fn blocked(&self) -> Vec<RequestId> {
        let blocked = self.queues.iter().filter(|(_, queue)| queue.is_blocked);
        blocked.map(|(request_id, _)| *request_id).collect()
    }

    /// What is here already waits too.
    pub(super) fn block(&mut self, request_id: RequestId) {
        let queue = self.queues.entry(request_id).or_default();
        if let Some(first) = queue.first() {
            self.order.remove(&first);
        }
        queue.is_blocked = true;
        queue.update(self.max_bytes);
    }

    /// It goes behind all that waits already. Times never go back, so its data comes `now`. When an
    /// object arrived is in the object.
    pub(super) fn unblock(&mut self, request_id: RequestId, now: Instant) {
        let Some(queue) = self.queues.get_mut(&request_id) else {
            return;
        };
        if !std::mem::take(&mut queue.is_blocked) {
            return;
        }
        for (number, queued) in &mut queue.items {
            queued.data.now = now;
            *number = self.number;
            self.number += 1;
        }
        // The numbers in it are not right any more.
        queue.streams = None;
        queue.update(self.max_bytes);
        if let Some(first) = queue.first() {
            self.order.insert(first, request_id);
            queue.list(request_id, &mut self.ready);
        } else {
            self.remove_last(request_id);
        }
    }

    /// Streams that have ended, of requests that are blocked or full: how many bytes they have here in all,
    /// and which request has the most of them.
    pub(super) fn ended(&self) -> (usize, Option<RequestId>) {
        let of_queue = |queue: &DataQueue| queue.streams.as_ref().map(|it| it.ended_bytes);
        let ended = self.queues.iter();
        let ended = ended.filter_map(|(id, queue)| Some((*id, of_queue(queue)?)));
        let most = ended.clone().max_by_key(|(_, bytes)| *bytes);
        let bytes = ended.map(|(_, bytes)| bytes).sum();
        (bytes, most.map(|(request_id, _)| request_id))
    }

    /// The older half of what has ended.
    pub(super) fn older_half(&self, request_id: RequestId) -> BTreeSet<DataStreamId> {
        let queue = self.queues.get(&request_id);
        let streams = queue.and_then(|queue| queue.streams.as_ref());
        streams.map(QueuedStreams::older_half).unwrap_or_default()
    }

    /// Throws away what is here of these streams, if the request is blocked or full. Returns how
    /// many bytes that was.
    pub(super) fn give_up(
        &mut self,
        request_id: RequestId,
        streams: &BTreeSet<DataStreamId>,
    ) -> usize {
        let queue = self.queues.get_mut(&request_id);
        let Some(queue) = queue.filter(|queue| queue.is_paused()) else {
            return 0;
        };
        if let Some(first) = queue.first() {
            self.order.remove(&first);
        }
        let bytes = queue.give_up(streams);
        queue.update(self.max_bytes);
        if let Some(first) = queue.first().filter(|_| !queue.is_blocked) {
            self.order.insert(first, request_id);
        }
        self.remove_last(request_id);
        bytes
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
            assert_eq!(queue.streams.is_some(), queue.is_paused());
            assert!(!queue.is_full || queue.bytes > self.max_bytes / 2);
            assert!(queue.is_full || queue.bytes == 0 || queue.bytes < self.max_bytes);
            if let Some(streams) = &queue.streams {
                let mut of_streams: HashMap<_, usize> = HashMap::new();
                let mut last = HashMap::new();
                for (number, queued) in &queue.items {
                    if let Some(id) = queued.data.message.item.data_stream_id() {
                        *of_streams.entry(id).or_default() += queued.bytes;
                        last.insert(id, *number);
                    }
                }
                let ended = streams.ended.iter().map(|(number, id)| {
                    assert_eq!(last[id], *number);
                    of_streams[id]
                });
                assert_eq!(streams.ended_bytes, ended.sum::<usize>());
            }
            if let Some(first) = queue.first().filter(|_| !queue.is_blocked) {
                order.insert(first, *request_id);
            }
        }
        assert_eq!(self.order, order);
        let listed = self.queues.iter().filter(|(_, queue)| queue.is_listed);
        assert!(listed.map(|(request_id, _)| request_id).eq(&self.ready));
    }
}
