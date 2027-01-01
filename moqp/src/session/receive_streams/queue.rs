//! Data on its way to the application, and how much of it there may be.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;

use super::data_stream::{DataStream, Receiver};
use super::{Ended, ReceiveStreams};
use crate::session::context::Context;
use crate::session::output::Output;
use crate::timers::TimerId;
use crate::{
    DataStreamId, MoQStatsEvent, PublishDone, RequestId, ResetStreamErrorCode, StreamId, Timed,
    TrackData, TrackItem, TransportAction,
};

/// Data for the application, and which stream it came from.
#[derive(Debug)]
pub(super) struct QueuedData {
    pub(super) data: Timed<TrackData>,
    pub(super) stream_id: Option<StreamId>,
    pub(super) bytes: usize,
}

/// What waits for an application that has paused a request.
#[derive(Debug, Default)]
pub(super) struct PausedData {
    pub(super) queue: Vec<QueuedData>,
    pub(super) bytes: usize,
    /// Streams in `queue` that go on: how much they have there, and whether they are subgroups of
    /// which the application knows nothing.
    open: HashMap<DataStreamId, (usize, bool)>,
    /// Subgroups that have ended. The oldest one is first.
    ended: VecDeque<(DataStreamId, usize)>,
    ended_bytes: usize,
}

impl PausedData {
    pub(super) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn push(&mut self, queued: QueuedData) {
        let item = &queued.data.message.item;
        if let Some(data_stream_id) = item.data_stream_id() {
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
        self.bytes += queued.bytes;
        self.queue.push(queued);
    }

    /// Throws away what is here of these streams. Returns how many bytes that was. The application
    /// is only told about those that it knows.
    fn give_up(&mut self, streams: &BTreeSet<DataStreamId>) -> usize {
        let before = self.bytes;
        let mut unseen = HashSet::new();
        let mut bytes = 0;
        self.queue.retain_mut(|queued| {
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
        self.open.retain(|id, _| !streams.contains(id));
        self.ended.retain(|(id, bytes)| {
            let is_kept = !streams.contains(id);
            if !is_kept {
                self.ended_bytes -= bytes;
            }
            is_kept
        });
        before - bytes
    }

    #[cfg(test)]
    pub(super) fn check(&self) {
        let of_queue = self.queue.iter().map(|queued| queued.bytes);
        assert_eq!(self.bytes, of_queue.sum());
        let of_ended = self.ended.iter().map(|(_, bytes)| bytes);
        assert_eq!(self.ended_bytes, of_ended.sum());
    }

    /// The older half of what has ended.
    fn older_half(&self) -> BTreeSet<DataStreamId> {
        let mut bytes = 0;
        let is_older = |(_, of_stream): &&(DataStreamId, usize)| {
            let is_older = bytes < self.ended_bytes.div_ceil(2);
            bytes += of_stream;
            is_older
        };
        self.ended
            .iter()
            .take_while(is_older)
            .map(|(id, _)| *id)
            .collect()
    }
}

impl ReceiveStreams {
    /// `stream`: the one that it counts for, if it is still open.
    pub(super) fn deliver(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: Option<(StreamId, &mut DataStream)>,
        request_id: RequestId,
        item: TrackItem,
    ) {
        let bytes = item.buffered_size();
        let stream_id = stream.map(|(stream_id, stream)| {
            stream.bytes += bytes;
            stream_id
        });
        self.add_bytes(output, bytes);
        let queued = QueuedData {
            data: Timed::new(context.now(), TrackData::new(request_id, item)),
            stream_id,
            bytes,
        };
        if let Some(paused) = self.paused_requests.get_mut(&request_id) {
            paused.push(queued);
        } else {
            self.queue.push_back(queued);
        }
        self.note_received(context, output);
    }

    /// Behind all data of the subscription.
    pub(in crate::session) fn deliver_publish_done(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        done: PublishDone,
    ) {
        let item = TrackItem::PublishDone(done);
        self.deliver(context, output, None, request_id, item);
    }

    /// Reports when the session is full, and when it is half empty again.
    fn note_received(&mut self, context: &Context, output: &mut Output) {
        let limit = context.settings().buffering_thresholds.per_session_receive;
        let is_full = if self.is_full {
            self.received_bytes > limit / 2
        } else {
            self.received_bytes >= limit
        };
        if std::mem::replace(&mut self.is_full, is_full) != is_full {
            output.emit_buffered(context);
        }
    }

    /// The next item for the application.
    pub(in crate::session) fn next_data(
        &mut self,
        context: &Context,
        output: &mut Output,
    ) -> Option<Timed<TrackData>> {
        let queued = self.queue.pop_front()?;
        let half = context.settings().buffering_thresholds.per_session_receive / 2;
        let was_over_half = self.received_bytes > half;
        self.on_data_taken(context, output, queued.stream_id, queued.bytes);
        if !output.is_closed() && !self.paused_streams.is_empty() {
            // There may be many of them, so only when it matters to all.
            if was_over_half && self.received_bytes <= half {
                self.resume_data_streams(context, output);
            } else if let Some(stream_id) = queued.stream_id {
                self.resume_data_stream(context, output, stream_id);
            }
        }
        Some(queued.data)
    }

    fn on_data_taken(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: Option<StreamId>,
        bytes: usize,
    ) {
        self.remove_bytes(output, bytes);
        if let Some(stream_id) = stream_id
            && let Some(stream) = self.streams.get_mut(&stream_id)
        {
            stream.bytes -= bytes;
        }
        self.note_received(context, output);
    }

    // --- Flow control by the application

    /// What is here already waits too.
    pub(in crate::session) fn pause_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) {
        let mut paused = PausedData::default();
        for queued in std::mem::take(&mut self.queue) {
            if queued.data.message.request_id == request_id {
                paused.push(queued);
            } else {
                self.queue.push_back(queued);
            }
        }
        self.paused_requests.insert(request_id, paused);
        for stream_id in self.open_streams(request_id) {
            if let Some(mut stream) = self.streams.remove(&stream_id) {
                self.limit_data_stream(context, output, stream_id, &mut stream);
                self.streams.insert(stream_id, stream);
            }
        }
    }

    fn resume_request(&mut self, context: &Context, request_id: RequestId) {
        let paused = self.paused_requests.remove(&request_id);
        for mut queued in paused.unwrap_or_default().queue {
            // Times never go back. When an object arrived is in the object.
            queued.data.now = context.now();
            self.queue.push_back(queued);
        }
    }

    /// The application wants its data again.
    pub(in crate::session) fn unpause_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) {
        self.resume_request(context, request_id);
        self.resume_data_streams(context, output);
    }

    /// At the end of the session: the application has to see how all of them end.
    pub(super) fn resume_all_requests(&mut self, context: &Context) {
        while let Some((&request_id, _)) = self.paused_requests.first_key_value() {
            self.resume_request(context, request_id);
        }
    }

    /// Nobody takes what this stream brings.
    fn is_paused_by_application(&self, stream: &DataStream) -> bool {
        if let Some(fetch) = stream.fetch() {
            return self.paused_requests.contains_key(&fetch.receiver);
        }
        let live = stream.alias().and_then(|alias| self.aliases.get(alias));
        !self.paused_requests.is_empty()
            && live.is_some_and(|live| {
                let is_paused = |id| self.paused_requests.contains_key(id);
                live.requests.iter().all(is_paused)
            })
    }

    /// The application has cancelled the request.
    pub(in crate::session) fn discard_data(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) {
        self.resume_request(context, request_id);
        let queue = std::mem::take(&mut self.queue);
        for queued in queue {
            if queued.data.message.request_id == request_id {
                self.on_data_taken(context, output, queued.stream_id, queued.bytes);
            } else {
                self.queue.push_back(queued);
            }
        }
        self.resume_data_streams(context, output);
    }

    /// Stops reading a stream that has too much waiting, or that makes all of
    /// them have too much. One with nothing waiting may always read, so there is
    /// no deadlock.
    pub(super) fn limit_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &mut DataStream,
    ) {
        self.check_unread(context, output, stream_id, stream);
        let limits = context.settings().buffering_thresholds;
        let is_full = stream.bytes > 0
            && (stream.bytes >= limits.per_stream_receive
                || self.received_bytes >= limits.per_session_receive);
        if !stream.paused
            && stream.end.is_none()
            && (is_full || self.is_paused_by_application(stream))
        {
            stream.paused = true;
            self.paused_streams.insert(stream_id);
            output.act(
                context,
                TransportAction::SetReadable {
                    stream_id,
                    enabled: false,
                },
            );
        }
    }

    /// At half the limit, so that it does not go back and forth.
    pub(in crate::session) fn resume_data_streams(
        &mut self,
        context: &Context,
        output: &mut Output,
    ) {
        for stream_id in self.paused_streams.clone() {
            self.resume_data_stream(context, output, stream_id);
        }
    }

    fn resume_data_stream(&mut self, context: &Context, output: &mut Output, stream_id: StreamId) {
        if !self.paused_streams.contains(&stream_id) {
            return;
        }
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            self.paused_streams.remove(&stream_id);
            return;
        };
        self.check_unread(context, output, stream_id, &mut stream);
        let limits = context.settings().buffering_thresholds;
        let has_room = self.received_bytes <= limits.per_session_receive / 2
            && stream.bytes <= limits.per_stream_receive / 2;
        if (stream.bytes == 0 || has_room) && !self.is_paused_by_application(&stream) {
            stream.paused = false;
            self.paused_streams.remove(&stream_id);
            output.act(
                context,
                TransportAction::SetReadable {
                    stream_id,
                    enabled: true,
                },
            );
        }
        self.streams.insert(stream_id, stream);
    }

    // --- Data that nobody reads

    /// A FETCH has only one stream, and it is not the publisher who decides how many there are.
    fn check_unread(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &mut DataStream,
    ) {
        let is_unread = stream.end.is_none()
            && stream.fetch().is_none()
            && (stream.is_held || self.is_paused_by_application(stream));
        if stream.unread_since.is_some() != is_unread {
            let since = is_unread.then_some(context.now());
            self.set_unread(context, output, stream_id, stream.unread_since, since);
            stream.unread_since = since;
        }
    }

    pub(super) fn set_unread(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        old: Option<Instant>,
        new: Option<Instant>,
    ) {
        if let Some(since) = old {
            self.unread_streams.remove(&(since, stream_id));
        }
        if let Some(since) = new {
            self.unread_streams.insert((since, stream_id));
        }
        if old != new {
            self.arm_unread_streams(context, output);
        }
    }

    fn arm_unread_streams(&mut self, context: &Context, output: &mut Output) {
        if output.is_closed() {
            return;
        }
        let is_over = self.unread_streams.len() > context.settings().max_unread_streams;
        let oldest = self.unread_streams.first().filter(|_| is_over);
        let at =
            oldest.map(|(since, _)| since.checked_add(context.settings().unread_stream_timeout));
        match at {
            Some(at) => output.arm_at(TimerId::UnreadStreams, at),
            None => output.cancel(TimerId::UnreadStreams),
        }
    }

    /// There are too many, and some have waited for too long.
    #[must_use]
    pub(in crate::session) fn give_up_unread_streams(
        &mut self,
        context: &Context,
        output: &mut Output,
    ) -> Vec<Ended> {
        let settings = *context.settings();
        let count = self
            .unread_streams
            .len()
            .saturating_sub(settings.max_unread_streams);
        let is_late = |since: Instant| {
            context.now().saturating_duration_since(since) >= settings.unread_stream_timeout
        };
        let oldest = self.unread_streams.iter().take(count);
        let oldest = oldest.take_while(|(since, _)| is_late(*since));
        let streams: Vec<_> = oldest.map(|(_, stream_id)| *stream_id).collect();
        let ended = self.give_up_streams(context, output, &streams);
        self.arm_unread_streams(context, output);
        ended
    }

    /// The peer can stop sending them, and open others. For the application, it is as if they had
    /// never come, or as if the peer had reset them.
    #[must_use]
    pub(super) fn give_up_streams(
        &mut self,
        context: &Context,
        output: &mut Output,
        streams: &[StreamId],
    ) -> Vec<Ended> {
        let code = ResetStreamErrorCode::CANCELLED;
        let mut given_up: BTreeMap<RequestId, BTreeSet<DataStreamId>> = BTreeMap::new();
        let mut requests = BTreeSet::new();
        for stream_id in streams {
            let Some(stream) = self.streams.get_mut(stream_id) else {
                continue;
            };
            let data_stream_id = stream.data_stream_id;
            let alias = stream.alias();
            let receivers = std::mem::take(&mut stream.receivers);
            requests.extend(self.requests_of(alias));
            for Receiver { request_id, .. } in receivers {
                given_up
                    .entry(request_id)
                    .or_default()
                    .insert(data_stream_id);
                // If the application does not know the stream, this goes as well.
                let item = TrackItem::Reset {
                    data_stream_id,
                    code,
                };
                self.deliver(context, output, None, request_id, item);
                self.stats(
                    context,
                    output,
                    request_id,
                    MoQStatsEvent::SubgroupReset {
                        data_stream_id,
                        code,
                    },
                );
            }
            self.stop_data_stream(context, output, *stream_id, code);
        }
        for (request_id, streams) in given_up {
            self.forget_data(context, output, request_id, &streams);
        }
        for request_id in &requests {
            if let Some(track) = self.tracks.get_mut(request_id) {
                for stream_id in streams {
                    track.open_streams.remove(stream_id);
                }
            }
        }
        requests.into_iter().map(Ended::Subscription).collect()
    }

    fn forget_data(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        streams: &BTreeSet<DataStreamId>,
    ) {
        if let Some(paused) = self.paused_requests.get_mut(&request_id) {
            let bytes = paused.give_up(streams);
            self.remove_bytes(output, bytes);
            self.note_received(context, output);
        }
    }

    /// Nobody can hold back a stream that has ended, but the application may have paused its
    /// request. If the session is full, and a good part of that is such data, the older half of it
    /// goes, for the request that has the most.
    pub(super) fn limit_ended_streams(&mut self, context: &Context, output: &mut Output) {
        let limit = context.settings().buffering_thresholds.per_session_receive;
        while self.received_bytes >= limit {
            let ended = |paused: &PausedData| paused.ended_bytes;
            let bytes: usize = self.paused_requests.values().map(ended).sum();
            let most = self.paused_requests.iter().max_by_key(|(_, it)| ended(it));
            let Some((&request_id, paused)) = most.filter(|_| bytes >= limit / 4) else {
                return;
            };
            let streams = paused.older_half();
            if streams.is_empty() {
                return;
            }
            for data_stream_id in &streams {
                let data_stream_id = *data_stream_id;
                let code = ResetStreamErrorCode::CANCELLED;
                self.stats(
                    context,
                    output,
                    request_id,
                    MoQStatsEvent::SubgroupReset {
                        data_stream_id,
                        code,
                    },
                );
            }
            self.forget_data(context, output, request_id, &streams);
        }
    }
}
