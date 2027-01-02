//! Data on its way to the application, and how much of it there may be.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use super::data_queues::QueuedData;
use super::data_stream::{DataStream, Receiver};
use super::{Ended, ReceiveStreams};
use crate::code::ResetStreamErrorCode;
use crate::message::PublishDone;
use crate::object::{DataStreamId, TrackItem};
use crate::session::context::Context;
use crate::session::output::Output;
use crate::stats::MoQStatsEvent;
use crate::timers::TimerId;
use crate::transport::{StreamId, TransportAction};
use crate::{RequestId, Timed, TrackData};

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
        let (tracks, fetches) = (&self.tracks, &self.fetches);
        self.queues.push(request_id, queued, || {
            tracks.contains_key(&request_id) || fetches.contains_key(&request_id)
        });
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
        let request_id = self.queues.first()?;
        self.next_data_of(context, output, request_id)
    }

    /// The same for one request.
    pub(in crate::session) fn next_data_of(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) -> Option<Timed<TrackData>> {
        let was_paused = self.queues.is_paused(request_id);
        let queued = self.queues.pop(request_id)?;
        let half = context.settings().buffering_thresholds.per_session_receive / 2;
        let was_over_half = self.received_bytes > half;
        self.on_data_taken(context, output, queued.stream_id, queued.bytes);
        if !output.is_closed() && !self.paused_streams.is_empty() {
            // There may be many of them, so only when it matters to all.
            let has_room = was_paused && !self.queues.is_paused(request_id);
            if has_room || was_over_half && self.received_bytes <= half {
                self.resume_data_streams(context, output);
            } else if let Some(stream_id) = queued.stream_id {
                self.resume_data_stream(context, output, stream_id);
            }
        }
        Some(queued.data)
    }

    /// A request whose data can be taken, since the last time that it was asked for.
    pub(in crate::session) fn poll_ready(&mut self) -> Option<RequestId> {
        self.queues.pop_ready()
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
        self.queues.block(request_id);
        for stream_id in self.open_streams(request_id) {
            if let Some(mut stream) = self.streams.remove(&stream_id) {
                self.limit_data_stream(context, output, stream_id, &mut stream);
                self.streams.insert(stream_id, stream);
            }
        }
    }

    /// The application wants its data again.
    pub(in crate::session) fn unpause_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) {
        self.queues.unblock(request_id, context.now());
        self.resume_data_streams(context, output);
    }

    /// At the end of the session: the application has to see how all of them end.
    pub(super) fn resume_all_requests(&mut self, context: &Context) {
        for request_id in self.queues.blocked() {
            self.queues.unblock(request_id, context.now());
        }
    }

    /// All requests that the stream is for are blocked or full.
    pub(super) fn waits_for_requests(&self, stream: &DataStream) -> bool {
        if let Some(fetch) = stream.fetch() {
            return self.queues.is_paused(fetch.receiver);
        }
        let live = stream.alias().and_then(|alias| self.aliases.get(alias));
        live.is_some_and(|live| live.requests.iter().all(|id| self.queues.is_paused(*id)))
    }

    /// The application has cancelled the request.
    pub(in crate::session) fn discard_data(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
    ) {
        for queued in self.queues.take(request_id) {
            self.on_data_taken(context, output, queued.stream_id, queued.bytes);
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
        if !stream.paused && stream.end.is_none() && (is_full || self.waits_for_requests(stream)) {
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

    /// Something comes on this stream. If we have stopped reading it, the connection has ended, and the
    /// transport hands over what it has. `false`: even for that, it is too much.
    pub(in crate::session) fn has_room_at_end(
        &mut self,
        context: &Context,
        stream_id: StreamId,
    ) -> bool {
        if !self.paused_streams.contains(&stream_id) {
            return true;
        }
        self.is_at_end = true;
        self.received_bytes < self.max_received_bytes(context)
    }

    /// What nobody can hold back may take so much.
    fn max_received_bytes(&self, context: &Context) -> usize {
        let limits = context.settings().buffering_thresholds;
        if self.is_at_end {
            limits
                .per_session_receive_at_end
                .max(limits.per_session_receive)
        } else {
            limits.per_session_receive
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

    pub(super) fn resume_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) {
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
        if (stream.bytes == 0 || has_room) && !self.waits_for_requests(&stream) {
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
            && (stream.is_held || self.waits_for_requests(stream));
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
    pub(in crate::session) fn give_up_streams(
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
        let was_paused = self.queues.is_paused(request_id);
        let bytes = self.queues.give_up(request_id, streams);
        self.remove_bytes(output, bytes);
        self.note_received(context, output);
        if was_paused && !self.queues.is_paused(request_id) {
            self.resume_data_streams(context, output);
        }
    }

    /// Nobody can hold back a stream that has ended, but the application may have paused its
    /// request, or be slow with it. If the session is full, and a good part of that is such data,
    /// the older half of it goes, for the request that has the most.
    pub(super) fn limit_ended_streams(&mut self, context: &Context, output: &mut Output) {
        let limit = self.max_received_bytes(context);
        while self.received_bytes >= limit {
            let (bytes, most) = self.queues.ended();
            let Some(request_id) = most.filter(|_| bytes >= limit / 4) else {
                return;
            };
            let streams = self.queues.older_half(request_id);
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
