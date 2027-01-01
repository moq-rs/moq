//! The data streams that we write, from credit to the last acknowledgement.
//!
//! What the application gives us waits here until the transport can take it, and
//! only a little of it waits in the transport. So a stream that becomes more
//! important can still overtake the others, and data that has become too old is
//! never sent.
//!
//! Many methods return a request: one of its streams has ended, and the end of the request may
//! have waited for that.

mod send_room;
mod stream_publisher;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use bytes::{Bytes, BytesMut};

use self::send_room::{Level, SendRoom, UnsentBytes, fits, high_water, low_water};
pub(super) use self::stream_publisher::{FetchStream, StreamPublisher};
use self::stream_publisher::{Flow, Unsent, subgroup_id};
use super::api_error;
use super::bidi_stream_control::TrackSettings;
use super::context::Context;
use super::output::Output;
use super::track_publisher::TrackPublisher;
use crate::codec::{EndOfRange, MoQObjectStreamWriter};
use crate::compat18::has_timeouts_per_subgroup;
use crate::delivery_timer::DeliveryTimeouts;
use crate::egress_ack_tracker::{EgressAckTracker, SentStream};
use crate::framer::SubgroupHeader;
use crate::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::timers::TimerId;
use crate::uni_stream_queue::{Lane, StreamRank, UniStreamQueue};
use crate::{
    AbsoluteLocation, DataStreamId, Error, Event, FlowControlState, MoQPublishError, MoQStatsEvent,
    ObjectHeader, ObjectStatus, RequestId, ResetStreamErrorCode, SendPriority, StreamId,
    TransportAction,
};

/// Bytes of one stream that wait in the transport, until it reports `Written`.
pub(crate) const MAX_IN_TRANSPORT: usize = 16 << 10;

/// A lane may open so many streams that wait for the network, however little credit there is.
const MIN_BUSY_STREAMS: usize = 16;

/// More than any subgroup or object header has, without the properties.
const MAX_HEADER_BYTES: usize = 64;

/// How the application names a stream.
pub(super) type StreamName = (RequestId, DataStreamId);

#[derive(Debug, Default)]
pub(super) struct SendStreams {
    requests: BTreeMap<RequestId, ServedRequest>,
    /// Those that are open.
    by_stream: HashMap<StreamId, StreamName>,
    /// They wait for credit.
    waiting: UniStreamQueue,
    /// Of all data streams: accepted from the application, but not yet by the
    /// transport.
    unsent: UnsentBytes,
    room: SendRoom,
    /// The application has not polled the event that says so.
    cancelled: HashSet<StreamName>,
    /// Those with a FIN, and request and control streams too.
    egress: EgressAckTracker,
    next_track_alias: u64,
}

/// What all streams of a request have in common.
#[derive(Debug)]
struct ServedRequest {
    /// Of the subscriber.
    priority: u8,
    /// As the subscriber sets them.
    timeouts: DeliveryTimeouts,
    /// The peer could not do anything with a stream before its request.
    is_on_wire: bool,
    /// That we have opened.
    stream_count: u64,
    /// That have not ended yet.
    streams: BTreeMap<DataStreamId, StreamPublisher>,
}

/// What the request of a stream says about its data now.
#[derive(Debug, Clone, Copy)]
pub(super) struct SendRules<'a> {
    pub(super) settings: &'a TrackSettings,
    pub(super) publisher: &'a TrackPublisher,
    /// The OK was sent or received.
    pub(super) accepted: bool,
}

impl SendRules<'_> {
    fn rank(&self, stream: &StreamPublisher) -> StreamRank {
        let (group, priority) = (stream.group, stream.publisher_priority);
        match &stream.fetch {
            Some(fetch) => self.publisher.rank_of_fetch(fetch, group, priority),
            None => self
                .publisher
                .rank(self.settings, group, stream.subgroup, priority),
        }
    }

    /// Whether an object of the subscription may go out now.
    pub(super) fn check_object(&self, header: &ObjectHeader) -> Result<(), Error> {
        if !self.settings.forward {
            return Err(api_error("the subscription is paused"));
        }
        let location = AbsoluteLocation::new(header.group, header.id);
        if !self.settings.range.contains(location) {
            return Err(api_error("the subscriber's filter leaves this object out"));
        }
        Ok(())
    }

    /// Whether the object passes the range filters, and whether there are any.
    fn check_range_filters(&self, stream: &StreamPublisher, header: &ObjectHeader) -> (bool, bool) {
        let filters = match stream.fetch {
            Some(_) => &stream.range_filters,
            None => &self.settings.range_filters,
        };
        let passes = filters.passes_object(header, self.publisher.default_priority);
        (passes, !filters.is_empty())
    }
}

/// An object whose payload follows.
#[derive(Debug, Clone, Copy)]
pub(super) struct NewObject<'a> {
    pub(super) header: &'a ObjectHeader,
    pub(super) length: u64,
    /// When it arrived.
    pub(super) at: Instant,
}

/// What has to follow an object.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// The filters leave it out.
    Nothing,
    /// `write_unsent`.
    Write,
    /// The same, but the stream only begins with this object. So first all streams get credit, as
    /// far as there is some.
    OpenAndWrite,
}

/// How a subgroup goes out that has waited for an object that passes.
struct FilteredBegin {
    /// It has written the header and the object.
    writer: MoQObjectStreamWriter,
    encoded_header: Bytes,
    contains_last_in_group: bool,
}

impl SendStreams {
    /// For a track that we publish on a new subscription. The next one gets the next number.
    pub(super) fn next_track_alias(&self) -> u64 {
        self.next_track_alias
    }

    pub(super) fn use_track_alias(&mut self) {
        self.next_track_alias += 1;
    }

    // --- Requests

    /// We send the data of this request.
    pub(super) fn add_request(
        &mut self,
        request_id: RequestId,
        settings: &TrackSettings,
        is_on_wire: bool,
    ) {
        let served = ServedRequest {
            priority: settings.priority,
            timeouts: settings.timeouts(),
            is_on_wire,
            stream_count: 0,
            streams: BTreeMap::new(),
        };
        self.requests.insert(request_id, served);
    }

    /// Now its streams can go out too.
    pub(super) fn on_request_opened(&mut self, request_id: RequestId) {
        if let Some(request) = self.requests.get_mut(&request_id) {
            request.is_on_wire = true;
            for data_stream_id in self.stream_ids(request_id) {
                self.wait_for_credit((request_id, data_stream_id));
            }
        }
    }

    pub(super) fn stream_ids(&self, request_id: RequestId) -> Vec<DataStreamId> {
        let request = self.requests.get(&request_id);
        request.map_or_else(Vec::new, |request| {
            request.streams.keys().copied().collect()
        })
    }

    /// That have not ended.
    pub(super) fn has_streams(&self, request_id: RequestId) -> bool {
        let request = self.requests.get(&request_id);
        request.is_some_and(|request| !request.streams.is_empty())
    }

    /// How many were opened.
    pub(super) fn stream_count(&self, request_id: RequestId) -> u64 {
        let request = self.requests.get(&request_id);
        request.map_or(0, |request| request.stream_count)
    }

    /// The application knows that the request is over.
    pub(super) fn remove_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        for data_stream_id in self.stream_ids(request_id) {
            self.reset_stream(context, output, (request_id, data_stream_id), code);
        }
        self.requests.remove(&request_id);
        self.update_room(context, output);
    }

    // --- Streams

    pub(super) fn contains(&self, name: StreamName) -> bool {
        self.get(name).is_some()
    }

    pub(super) fn by_stream(&self, stream_id: StreamId) -> Option<StreamName> {
        self.by_stream.get(&stream_id).copied()
    }

    fn get(&self, (request_id, data_stream_id): StreamName) -> Option<&StreamPublisher> {
        let request = self.requests.get(&request_id)?;
        request.streams.get(&data_stream_id)
    }

    fn get_mut(
        &mut self,
        (request_id, data_stream_id): StreamName,
    ) -> Option<&mut StreamPublisher> {
        let request = self.requests.get_mut(&request_id)?;
        request.streams.get_mut(&data_stream_id)
    }

    /// One that the application has not ended.
    fn open_stream(&mut self, name: StreamName) -> Result<&mut StreamPublisher, Error> {
        self.get_mut(name)
            .filter(|stream| !stream.fin)
            .ok_or(Error::UnknownId)
    }

    /// Whether the application writes this stream, and it is one of a subscription. An error: it
    /// has ended, or never was.
    pub(super) fn is_subgroup(&mut self, name: StreamName) -> Result<bool, Error> {
        Ok(self.open_stream(name)?.fetch.is_none())
    }

    /// The lane of the stream in the queues, and its subscriber priority.
    fn lane_of(&self, name: StreamName) -> (Lane, u8) {
        let (request_id, data_stream_id) = name;
        let request = self.requests.get(&request_id);
        let of_request = request.map_or(u8::MAX, |request| request.priority);
        match self.get(name) {
            Some(stream) => (
                stream.lane(request_id, data_stream_id),
                stream.own_priority().unwrap_or(of_request),
            ),
            None => ((request_id, None), of_request),
        }
    }

    fn subscriber_timeouts(&self, request_id: RequestId) -> DeliveryTimeouts {
        let request = self.requests.get(&request_id);
        request.map_or_else(DeliveryTimeouts::default, |request| request.timeouts)
    }

    fn add_unsent(&mut self, output: &mut Output, lane: Lane, rank: StreamRank, bytes: usize) {
        self.unsent.add(lane, rank, bytes);
        output.set_unsent(self.unsent.total());
    }

    fn remove_unsent(&mut self, output: &mut Output, lane: Lane, bytes: usize) {
        self.unsent.remove(lane, bytes);
        output.set_unsent(self.unsent.total());
    }

    /// Whether one more stream can wait for credit, with its header.
    pub(super) fn check_room_for_stream(&self, context: &Context) -> Result<(), Error> {
        let limit = context.settings().buffering_thresholds.per_session_send;
        if fits(self.unsent.total(), MAX_HEADER_BYTES, limit) {
            Ok(())
        } else {
            Err(MoQPublishError::TooFarBehind.into())
        }
    }

    /// A new stream, with its header. It waits for credit, so streams have to be opened next, and
    /// then `update_room` has to follow.
    pub(super) fn add_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        stream: StreamPublisher,
    ) {
        let Some(request) = self.requests.get_mut(&name.0) else {
            return;
        };
        let (bytes, rank) = (stream.buffered(), stream.rank);
        let lane = stream.lane(name.0, name.1);
        request.streams.insert(name.1, stream);
        self.add_unsent(output, lane, rank, bytes);
        // A FETCH has its place only now.
        self.update_rank(context, output, name, rules, false);
        self.wait_for_credit(name);
    }

    /// The same for a subgroup.
    pub(super) fn add_subgroup(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        header: SubgroupHeader,
    ) {
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::subgroup(&mut buf, context.version(), header);
        let (rank, timeouts) = subgroup_rank(rules, &header);
        let stream = StreamPublisher::new(writer, &header, buf.freeze(), timeouts, rank);
        self.add_stream(context, output, name, rules, stream);
    }

    /// The same, but only objects that pass the range filters go out, and the stream begins with
    /// the first of them. It gets no credit yet, but the application may write as soon as there is
    /// room.
    pub(super) fn add_filtered_subgroup(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        header: SubgroupHeader,
    ) {
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::subgroup(&mut buf, context.version(), header);
        let (rank, timeouts) = subgroup_rank(rules, &header);
        let stream = StreamPublisher::not_begun(writer, header, timeouts, rank);
        if let Some(request) = self.requests.get_mut(&name.0) {
            request.streams.insert(name.1, stream);
            let (lane, subscriber) = self.lane_of(name);
            self.room.wait(lane, subscriber, rank, name.1);
        }
        self.update_room(context, output);
    }

    // --- Credit

    /// Streams wait for credit only when their request is on the wire: the peer
    /// could not do anything with them before.
    fn wait_for_credit(&mut self, name: StreamName) {
        let (lane, subscriber) = self.lane_of(name);
        let request = self.requests.get(&name.0);
        if request.is_some_and(|request| request.is_on_wire)
            && let Some(stream) = self.get(name)
            && stream.stream_id.is_none()
            && stream.not_begun.is_none()
        {
            let rank = stream.rank;
            self.waiting.push(lane, subscriber, rank, name.1);
        }
    }

    /// Whether streams may be opened now that could not before.
    pub(super) fn take_may_open(&mut self) -> bool {
        std::mem::take(&mut self.room.may_open)
    }

    /// The most important stream that waits for credit, if it may have some.
    pub(super) fn next_to_open(&mut self, credit: u64) -> Option<StreamName> {
        if credit == 0 {
            return None;
        }
        // Streams that are open and wait for the network use up the credit, so others
        // could not begin any. Who has more of them than there is credit has enough.
        let limit = usize::try_from(credit).unwrap_or(usize::MAX);
        let limit = limit.max(MIN_BUSY_STREAMS);
        let busy = &self.room.busy;
        self.waiting
            .pop_if(|lane| busy.get(&lane).is_none_or(|count| *count < limit))
    }

    #[must_use]
    pub(super) fn open(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        stream_id: StreamId,
    ) -> Option<RequestId> {
        let (_, subscriber) = self.lane_of(name);
        let request = self.requests.get_mut(&name.0)?;
        let stream = request.streams.get_mut(&name.1)?;
        stream.stream_id = Some(stream_id);
        stream.flow = Flow::Blocked;
        let create = TransportAction::CreateUniStream {
            stream_id,
            priority: to_send_priority(name.0, subscriber, stream.rank),
        };
        let fetch = stream.fetch;
        request.stream_count += 1;
        self.by_stream.insert(stream_id, name);
        output.act(context, create);
        let event = match fetch {
            Some(_) => MoQStatsEvent::FetchBegin,
            None => MoQStatsEvent::SubscriptionStreamOpened {
                data_stream_id: name.1,
            },
        };
        output.publisher_stats(context, name.0, event);
        let ended = self.write_unsent(context, output, name);
        let Some(code) = fetch.and_then(|fetch| fetch.reset) else {
            return ended;
        };
        self.reset_stream(context, output, name, code);
        self.update_room(context, output);
        Some(name.0)
    }

    // --- Writing

    /// Whether this many more bytes can wait. If not, nothing has changed, and
    /// the application may try again after the next `Unblocked`.
    fn check_room(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        additional: usize,
    ) -> Result<(), Error> {
        let limits = context.settings().buffering_thresholds;
        let stream = self.get(name).ok_or(Error::UnknownId)?;
        let is_unblocked = stream.flow == Flow::Unblocked;
        if !fits(stream.buffered(), additional, limits.per_stream_send) {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        if fits(self.unsent.total(), additional, limits.per_session_send) {
            return Ok(());
        }
        if is_unblocked {
            self.wait_for_room(context, output, name);
        }
        self.room.level = Level::Full;
        Err(MoQPublishError::TooFarBehind.into())
    }

    /// `at`: when its object arrived. Must be followed by `write_unsent`.
    fn push_unsent(&mut self, output: &mut Output, name: StreamName, data: Bytes, at: Instant) {
        let len = data.len();
        if len > 0
            && let Some(stream) = self.get_mut(name)
        {
            stream.unsent.push_back(Unsent { data, at: Some(at) });
            stream.unsent_bytes += len;
            let (lane, rank) = (stream.lane(name.0, name.1), stream.rank);
            self.add_unsent(output, lane, rank, len);
        }
    }

    pub(super) fn begin_object(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        object: NewObject<'_>,
    ) -> Result<Next, Error> {
        let NewObject { header, length, at } = object;
        let stream = self.open_stream(name)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        if stream.is_last {
            let reason = "an object after the end of the group";
            return Err(MoQPublishError::MalformedTrack(reason).into());
        }
        let fetch = stream.fetch;
        let location = AbsoluteLocation::new(header.group, header.id);
        let mut header = Cow::Borrowed(header);
        match &fetch {
            None => rules.check_object(&header)?,
            Some(fetch) if fetch.range.is_some_and(|range| !range.contains(location)) => {
                return Err(api_error(
                    "the object is outside of what the subscriber wants",
                ));
            }
            Some(_) => {
                // Here, each object has a priority. Before FETCH_OK, only the application knows
                // that of the track.
                if header.priority.is_none() && rules.accepted {
                    let priority = rules.publisher.default_priority;
                    header.to_mut().priority = Some(priority.unwrap_or(DEFAULT_PUBLISHER_PRIORITY));
                }
            }
        }
        let header = &*header;
        let (passes, is_filtered) = rules.check_range_filters(stream, header);
        let version = context.version();
        let mut buf = BytesMut::new();
        let mut begin = None;
        if passes {
            let headers = if stream.not_begun.is_some() { 2 } else { 1 };
            let additional = headers * MAX_HEADER_BYTES + header.extensions.len();
            self.check_room(context, output, name, additional)?;
            let stream = self.open_stream(name)?;
            if let Some(subgroup) = stream.header_from_here(is_filtered) {
                let mut encoded_header = BytesMut::new();
                let mut writer =
                    MoQObjectStreamWriter::subgroup(&mut encoded_header, version, subgroup);
                writer.write_object(&mut buf, header, length)?;
                begin = Some(FilteredBegin {
                    writer,
                    encoded_header: encoded_header.freeze(),
                    contains_last_in_group: subgroup.options.contains_last_in_group,
                });
            } else {
                stream.writer.write_object(&mut buf, header, length)?;
            }
        }
        let has_begun = begin.is_some();
        if let Some(begin) = begin {
            self.begin_filtered(context, output, name, begin);
        }
        let stream = self.open_stream(name)?;
        stream.filtered_out = (!passes).then_some(location);
        stream.missing_payload = length;
        stream.is_last = header.status != ObjectStatus::Normal;
        let is_first = stream.object_at.replace(at).is_none();
        if is_first && stream.begins_with_first_object && has_timeouts_per_subgroup(version) {
            stream.timeouts.override_with(&header.extensions);
        }
        if fetch.is_some() {
            let new = (header.group, header.priority);
            let old = (stream.group, stream.publisher_priority);
            (stream.group, stream.publisher_priority) = new;
            if old != new {
                self.update_rank(context, output, name, rules, false);
            }
        } else if stream.subgroup.is_none() {
            stream.subgroup = Some(header.id);
            self.update_rank(context, output, name, rules, false);
        }
        if !passes {
            return Ok(Next::Nothing);
        }
        self.push_unsent(output, name, buf.freeze(), at);
        if !has_begun {
            return Ok(Next::Write);
        }
        self.wait_for_credit(name);
        Ok(Next::OpenAndWrite)
    }

    /// The first object passes. Must be followed by that object, and `wait_for_credit`.
    fn begin_filtered(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        begin: FilteredBegin,
    ) {
        let (lane, _) = self.lane_of(name);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        let len = begin.encoded_header.len();
        stream.not_begun = None;
        stream.writer = begin.writer;
        stream.contains_last_in_group = begin.contains_last_in_group;
        stream.unsent_bytes += len;
        stream.unsent.push_back(Unsent {
            data: begin.encoded_header,
            at: None,
        });
        let was_unblocked = stream.flow == Flow::Unblocked;
        stream.flow = Flow::WaitsForCredit;
        let rank = stream.rank;
        self.add_unsent(output, lane, rank, len);
        self.room.leave(lane, rank, name.1);
        if was_unblocked {
            output.emit_flow(context, name, FlowControlState::Blocked);
        }
    }

    pub(super) fn object_payload(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        payload: Bytes,
    ) -> Result<Option<RequestId>, Error> {
        let len = payload.len();
        let stream = self.open_stream(name)?;
        let (Some(missing), Some(at)) = (
            stream.missing_payload.checked_sub(len as u64),
            stream.object_at,
        ) else {
            return Err(api_error("more payload than the object has"));
        };
        if stream.filtered_out.is_some() {
            stream.missing_payload = missing;
            return Ok(None);
        }
        self.check_room(context, output, name, len)?;
        self.open_stream(name)?.missing_payload = missing;
        self.push_unsent(output, name, payload, at);
        Ok(self.write_unsent(context, output, name))
    }

    /// Objects up to `end` are missing.
    pub(super) fn end_of_range(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        kind: EndOfRange,
        end: AbsoluteLocation,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        let Some(fetch) = &stream.fetch else {
            return Err(api_error("this item is only for a FETCH or a fill"));
        };
        if fetch.range.is_some_and(|range| !range.contains(end)) {
            return Err(api_error("the end is outside of what the subscriber wants"));
        }
        self.check_room(context, output, name, 2 * MAX_HEADER_BYTES)?;
        let mut buf = BytesMut::new();
        let stream = self.open_stream(name)?;
        let mut writer = stream.writer;
        if let Some(filtered_out) = stream.filtered_out
            && kind != EndOfRange::Unknown
        {
            // The range begins behind the last object that the subscriber gets. But the filters
            // have left out some after that, and those exist.
            writer.write_end_of_range(&mut buf, EndOfRange::Unknown, filtered_out)?;
        }
        writer.write_end_of_range(&mut buf, kind, end)?;
        stream.writer = writer;
        stream.filtered_out = None;
        self.push_unsent(output, name, buf.freeze(), context.now());
        Ok(self.write_unsent(context, output, name))
    }

    /// The application knows that no more objects will come, but may not have
    /// given us all of them.
    pub(super) fn subgroup_complete(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        at: Instant,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.fetch.is_some() {
            return Err(api_error("only a subgroup can be complete"));
        }
        stream.complete_at.get_or_insert(at);
        Ok(self.write_unsent(context, output, name))
    }

    /// The application has written all.
    pub(super) fn end_of_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        of_fetch: bool,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.fetch.is_some() != of_fetch {
            return Err(api_error("this item ends the other kind of stream"));
        }
        if stream.missing_payload > 0 {
            return Err(api_error("the last object is not complete"));
        }
        // Either nobody has heard of the stream, or its header has promised the last object of
        // the group, and the filters that have come since have left that one out. With a FIN, the
        // subscriber would take another one for the last (11.3.1).
        let is_cut_off = stream.contains_last_in_group && stream.filtered_out.is_some();
        if stream.not_begun.is_some() || is_cut_off {
            self.reset_stream(context, output, name, ResetStreamErrorCode::CANCELLED);
            self.update_room(context, output);
            return Ok(Some(name.0));
        }
        stream.fin = true;
        stream.complete_at.get_or_insert(context.now());
        Ok(self.write_unsent(context, output, name))
    }

    /// As much as the transport can take. Also ends the stream, if the
    /// application has, and takes care of timeouts and flow control.
    #[must_use]
    pub(super) fn write_unsent(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
    ) -> Option<RequestId> {
        let limit = context.settings().buffering_thresholds.per_stream_send;
        let limit = high_water(limit).min(MAX_IN_TRANSPORT);
        loop {
            // Each object is checked before it goes to the transport.
            let ended = self.check_deadline(context, output, name);
            if ended.is_some() {
                return ended;
            }
            let stream = self.get_mut(name)?;
            let Some(stream_id) = stream.stream_id else {
                break;
            };
            let room = limit.saturating_sub(stream.in_transport());
            let Some(next) = stream.unsent.front_mut() else {
                if stream.fin && stream.fetch.is_none_or(|fetch| fetch.reset.is_none()) {
                    self.finish_stream(context, output, name, stream_id);
                    return Some(name.0);
                }
                break;
            };
            if room == 0 {
                break;
            }
            let data = next.data.split_to(room.min(next.data.len()));
            if next.data.is_empty() {
                stream.unsent.pop_front();
            }
            stream.unsent_bytes -= data.len();
            stream.handed += data.len() as u64;
            let write = TransportAction::WriteStreamData {
                stream_id,
                data,
                fin: false,
            };
            output.act(context, write);
        }
        self.update_flow_control(context, output, name);
        None
    }

    // --- The end of a stream

    fn finish_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        stream_id: StreamId,
    ) {
        let fin = TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::new(),
            fin: true,
        };
        output.act(context, fin);
        let subscriber = self.subscriber_timeouts(name.0);
        let Some(stream) = self.take_stream(output, name) else {
            return;
        };
        // What the transport still holds counts on.
        let lane = stream.lane(name.0, name.1);
        self.add_unsent(output, lane, stream.rank, stream.in_transport());
        self.room.set_busy(lane, false, stream.in_transport() > 0);
        let sent = SentStream {
            request_id: name.0,
            data_stream_id: name.1,
            priority: stream.own_priority(),
            rank: stream.rank,
            handed: stream.handed,
            written: stream.written,
            timeouts: stream.timeouts,
            complete_at: stream.complete_at.unwrap_or(context.now()),
        };
        self.track_egress(context, output, stream_id, Some(sent));
        self.check_sent_deadline(context, output, stream_id, sent, subscriber);
        let event = match stream.fetch {
            Some(_) => MoQStatsEvent::FetchEnd,
            None => MoQStatsEvent::SubscriptionStreamClosed {
                data_stream_id: name.1,
            },
        };
        output.publisher_stats(context, name.0, event);
        self.update_room(context, output);
    }

    /// The stream leaves all books.
    fn take_stream(&mut self, output: &mut Output, name: StreamName) -> Option<StreamPublisher> {
        let request = self.requests.get_mut(&name.0)?;
        let stream = request.streams.remove(&name.1)?;
        if let Some(stream_id) = stream.stream_id {
            self.by_stream.remove(&stream_id);
        }
        let lane = stream.lane(name.0, name.1);
        self.remove_unsent(output, lane, stream.buffered());
        self.room.set_busy(lane, stream.is_busy, false);
        self.waiting.remove(lane, stream.rank, name.1);
        self.room.leave(lane, stream.rank, name.1);
        output.cancel(TimerId::DataStream(name.0, name.1));
        Some(stream)
    }

    /// One that still waits for credit is never opened, and does not count. The
    /// caller lets the others use the room (`update_room`).
    fn reset_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        code: ResetStreamErrorCode,
    ) {
        if let Some(stream) = self.take_stream(output, name)
            && let Some(stream_id) = stream.stream_id
        {
            output.act(context, TransportAction::ResetStream { stream_id, code });
            let data_stream_id = name.1;
            let event = MoQStatsEvent::SubgroupReset {
                data_stream_id,
                code,
            };
            output.publisher_stats(context, name.0, event);
        }
    }

    /// By the application.
    pub(super) fn reset(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        code: ResetStreamErrorCode,
    ) -> Result<(), Error> {
        self.open_stream(name)?;
        if !self.fail_waiting_fill(output, name, code) {
            self.reset_stream(context, output, name, code);
        }
        self.update_room(context, output);
        Ok(())
    }

    /// Keeps a fill that waits for credit, because the subscriber has to see that it failed.
    /// `false`: it can go.
    fn fail_waiting_fill(
        &mut self,
        output: &mut Output,
        name: StreamName,
        code: ResetStreamErrorCode,
    ) -> bool {
        let Some(stream) = self.get_mut(name) else {
            return false;
        };
        if !stream.is_fill() || stream.stream_id.is_some() {
            return false;
        }
        let bytes = stream.fail_later(code);
        let lane = stream.lane(name.0, name.1);
        self.remove_unsent(output, lane, bytes);
        true
    }

    /// Not by the application: the peer does not want this subgroup, or it is too old.
    pub(super) fn cancel_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        code: ResetStreamErrorCode,
    ) {
        self.cancel(context, output, name, code);
        self.update_room(context, output);
    }

    /// Each of them has its own end, before that of the request.
    pub(super) fn cancel_streams(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        for data_stream_id in self.stream_ids(request_id) {
            self.cancel(context, output, (request_id, data_stream_id), code);
        }
        self.update_room(context, output);
    }

    fn cancel(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        code: ResetStreamErrorCode,
    ) {
        let is_open = self.open_stream(name).is_ok();
        self.reset_stream(context, output, name, code);
        if is_open {
            self.cancelled.insert(name);
            let (request_id, data_stream_id) = name;
            let event = Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                code,
            };
            output.emit(context, event);
        }
    }

    /// We have ended it, and the application cannot know that yet.
    pub(super) fn is_cancelled(&self, name: StreamName) -> bool {
        self.cancelled.contains(&name)
    }

    /// The application has polled the event.
    pub(super) fn on_cancel_polled(&mut self, name: StreamName) {
        self.cancelled.remove(&name);
    }

    // --- What the transport reports

    #[must_use]
    pub(super) fn on_written(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        total: u64,
    ) -> Option<RequestId> {
        if let Some(name) = self.by_stream(stream_id) {
            let stream = self.get_mut(name)?;
            let written = accepted(stream.handed, &mut stream.written, total);
            let lane = stream.lane(name.0, name.1);
            self.remove_unsent(output, lane, written);
            self.room.check_later(lane);
            return self.write_unsent(context, output, name);
        }
        let sent = self.egress.data_stream(stream_id)?;
        let was_busy = sent.is_busy();
        let written = accepted(sent.handed, &mut sent.written, total);
        let (lane, is_busy) = (sent.lane(), sent.is_busy());
        self.room.set_busy(lane, was_busy, is_busy);
        self.remove_unsent(output, lane, written);
        self.room.check_later(lane);
        self.update_room(context, output);
        None
    }

    /// Everything that we have ended has arrived.
    pub(super) fn is_idle(&self) -> bool {
        self.egress.is_idle()
    }

    /// A control or request stream has a FIN, and the peer has not acknowledged it yet.
    pub(super) fn on_other_finished(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) {
        self.track_egress(context, output, stream_id, None);
    }

    fn track_egress(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: Option<SentStream>,
    ) {
        if let Some((stream_id, stream)) = self.egress.on_write(stream_id, stream) {
            self.release_sent(context, output, stream_id, stream);
        }
    }

    /// The peer has acknowledged all of a stream.
    pub(super) fn on_finished(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) {
        if let Some(sent) = self.on_write_complete(context, output, stream_id)
            && context.settings().events.delivery
        {
            let event = Event::Delivered {
                request_id: sent.request_id,
                data_stream_id: sent.data_stream_id,
                latency: context.now().saturating_duration_since(sent.complete_at),
            };
            output.emit_optional(context, event);
        }
    }

    /// The peer does not want one that we have ended. The transport drops what we sent, and will
    /// not report that it arrived.
    pub(super) fn on_stop_sending(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) {
        self.reset_sent(context, output, stream_id, code);
    }

    /// Nothing of the stream is under way any more. Returns what it was, if it
    /// was a data stream.
    fn on_write_complete(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) -> Option<SentStream> {
        let stream = self.egress.on_write_complete(stream_id);
        self.release_sent(context, output, stream_id, stream);
        stream
    }

    fn release_sent(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: Option<SentStream>,
    ) {
        if let Some(stream) = stream {
            output.cancel(TimerId::Delivery(stream_id));
            let written = accepted(stream.handed, &mut { stream.written }, u64::MAX);
            self.remove_unsent(output, stream.lane(), written);
            self.room.set_busy(stream.lane(), stream.is_busy(), false);
            self.room.check_later(stream.lane());
            self.update_room(context, output);
        }
    }

    // --- Timeouts

    /// Ends a stream whose data is too old, or sets the timer for that.
    #[must_use]
    pub(super) fn check_deadline(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
    ) -> Option<RequestId> {
        let subscriber = self.subscriber_timeouts(name.0);
        let stream = self.get(name)?;
        if stream.fetch.is_some() {
            return None; // Delivery timeouts are not for a FETCH.
        }
        let deadline = stream.deadline(stream.timeouts.effective(subscriber));
        if deadline.is_some_and(|deadline| deadline <= context.now()) {
            let code = ResetStreamErrorCode::DELIVERY_TIMEOUT;
            self.cancel_stream(context, output, name, code);
            return Some(name.0);
        }
        output.arm_at(TimerId::DataStream(name.0, name.1), deadline);
        None
    }

    /// After the FIN, only the timeout of the subgroup counts: until the peer has
    /// acknowledged all of it.
    fn check_sent_deadline(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        sent: SentStream,
        subscriber: DeliveryTimeouts,
    ) {
        let timeouts = sent.timeouts.effective(subscriber);
        let deadline = timeouts.subgroup_deadline(sent.complete_at);
        if deadline.is_some_and(|deadline| deadline <= context.now()) {
            self.on_delivery_timeout(context, output, stream_id);
        } else {
            output.arm_at(TimerId::Delivery(stream_id), deadline);
        }
    }

    /// The peer has not acknowledged a whole subgroup in time. For the
    /// application the stream has ended before.
    pub(super) fn on_delivery_timeout(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) {
        let code = ResetStreamErrorCode::DELIVERY_TIMEOUT;
        self.reset_sent(context, output, stream_id, code);
    }

    /// One that has a FIN already.
    fn reset_sent(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) {
        if let Some(sent) = self.on_write_complete(context, output, stream_id) {
            output.act(context, TransportAction::ResetStream { stream_id, code });
            let data_stream_id = sent.data_stream_id;
            let event = MoQStatsEvent::SubgroupReset {
                data_stream_id,
                code,
            };
            output.publisher_stats(context, sent.request_id, event);
        }
    }

    // --- Flow control

    /// After anything that changes how much waits.
    fn update_flow_control(&mut self, context: &Context, output: &mut Output, name: StreamName) {
        let limit = context.settings().buffering_thresholds.per_stream_send;
        // First, because the stream itself may be what fills the session.
        self.update_level(context, output);
        let (level, granted) = (self.room.level, self.room.granted);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        let (buffered, rank) = (stream.buffered(), stream.rank);
        let lane = stream.lane(name.0, name.1);
        let is_busy = stream.stream_id.is_some() && buffered > 0;
        let was_busy = std::mem::replace(&mut stream.is_busy, is_busy);
        if stream.fin {
            // The application does not write any more, so it needs no room.
            if stream.flow != Flow::WaitsForCredit {
                stream.flow = Flow::Blocked;
                self.room.leave(lane, rank, name.1);
            }
        } else if stream.flow == Flow::Unblocked && buffered >= high_water(limit) {
            stream.flow = Flow::Blocked;
            self.room.leave(lane, rank, name.1);
            output.emit_flow(context, name, FlowControlState::Blocked);
        } else if stream.flow == Flow::Unblocked && level != Level::Open {
            let (_, subscriber) = self.lane_of(name);
            let priority = to_send_priority(name.0, subscriber, rank);
            let may_use_reserve = self.may_use_reserve(context, lane, rank);
            let is_granted = granted == Some(name);
            if may_use_reserve
                && (is_granted || level == Level::Reserve && self.beats_granted(priority))
            {
                self.room.granted = Some(name);
            } else if level == Level::Reserve
                && self.unsent.of(lane) < self.share(context)
                && self.beats_shared(lane, rank, name.1)
            {
                self.room.shared.insert(lane, name.1);
            } else {
                self.wait_for_room(context, output, name);
            }
        } else if stream.flow == Flow::Blocked && buffered <= low_water(limit) {
            stream.flow = Flow::WaitsForRoom;
            let (lane, subscriber) = self.lane_of(name);
            self.room.wait(lane, subscriber, rank, name.1);
        }
        self.room.set_busy(lane, was_busy, is_busy);
        self.update_room(context, output);
    }

    /// An unblocked stream has to stop, because the session is full.
    fn wait_for_room(&mut self, context: &Context, output: &mut Output, name: StreamName) {
        let (lane, subscriber) = self.lane_of(name);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        stream.flow = Flow::WaitsForRoom;
        let rank = stream.rank;
        self.room.leave(lane, rank, name.1);
        self.room.wait(lane, subscriber, rank, name.1);
        output.emit_flow(context, name, FlowControlState::Blocked);
    }

    /// How much more the whole session may have.
    fn free(&self, context: &Context) -> usize {
        let limit = context.settings().buffering_thresholds.per_session_send;
        limit.saturating_sub(self.unsent.total())
    }

    /// A lane that has as much as is free gets nothing out of the reserve. Otherwise equal streams
    /// would take turns until nothing is left of it, and then nobody could go on. But what comes
    /// before the rest of its lane, like the newest group, must not wait for that rest.
    fn may_use_reserve(&self, context: &Context, lane: Lane, rank: StreamRank) -> bool {
        let limit = if self.unsent.is_first(lane, rank) {
            self.free(context).saturating_mul(3)
        } else {
            self.free(context)
        };
        self.unsent.of(lane) < limit
    }

    /// What a lane may have while others fill the session. Otherwise one with a single stream,
    /// which has a limit of its own, would get less of the network than one with many. It
    /// becomes less when many lanes need it, and leaves something for the most important
    /// stream.
    fn share(&self, context: &Context) -> usize {
        self.free(context) / 64
    }

    /// Whether a stream is the one that uses the share of its lane, or comes before it.
    fn beats_shared(&self, lane: Lane, rank: StreamRank, data_stream_id: DataStreamId) -> bool {
        let Some(&shared) = self.room.shared.get(&lane) else {
            return true;
        };
        let stream = self.get((lane.0, shared));
        shared == data_stream_id || stream.is_none_or(|stream| rank < stream.rank)
    }

    /// Unblocks a stream of each lane that has little, although the session has much.
    fn share_room(&mut self, context: &Context, output: &mut Output) {
        for lane in std::mem::take(&mut self.room.to_check) {
            if self.unsent.of(lane) <= self.share(context) / 2
                && let Some((rank, data_stream_id)) = self.room.waiting.first_of(lane)
                && self.beats_shared(lane, rank, data_stream_id)
                && self.room.waiting.pop_first_of(lane)
            {
                self.room.shared.insert(lane, data_stream_id);
                self.unblock(context, output, (lane.0, data_stream_id));
            }
        }
    }

    fn unblock(&mut self, context: &Context, output: &mut Output, name: StreamName) {
        if let Some(stream) = self.get_mut(name) {
            stream.flow = Flow::Unblocked;
            output.emit_flow(context, name, FlowControlState::Unblocked);
        }
    }

    /// Whether a stream is more important than the one that has the rest of the
    /// room. If they are equal, it has to wait for its turn.
    fn beats_granted(&self, priority: SendPriority) -> bool {
        let Some(name) = self.room.granted else {
            return true;
        };
        let (_, subscriber) = self.lane_of(name);
        let granted = self.get(name);
        granted.is_none_or(|granted| priority < to_send_priority(name.0, subscriber, granted.rank))
    }

    fn update_level(&mut self, context: &Context, output: &mut Output) {
        let limit = context.settings().buffering_thresholds.per_session_send;
        let bytes = self.unsent.total();
        let before = self.room.level;
        let level = if bytes <= low_water(limit) {
            Level::Open
        } else if bytes < high_water(limit) {
            // It goes on when there is more room than this.
            match before {
                Level::Open => Level::Open,
                Level::Reserve | Level::Full => Level::Reserve,
            }
        } else if bytes >= limit || before == Level::Full {
            Level::Full
        } else {
            Level::Reserve
        };
        self.room.level = level;
        if (before == Level::Open) != (level == Level::Open) {
            output.emit_buffered(context);
        }
    }

    /// Unblocks those that there is room for.
    pub(super) fn update_room(&mut self, context: &Context, output: &mut Output) {
        self.update_level(context, output);
        if self.room.level == Level::Open {
            self.room.granted = None;
            self.room.shared.clear();
        }
        if self.room.waiting.is_empty() {
            return;
        }
        while let Some((subscriber, rank, request_id, data_stream_id)) = self.room.waiting.peek() {
            let priority = to_send_priority(request_id, subscriber, rank);
            let is_next = match self.room.level {
                Level::Open => true,
                Level::Reserve => {
                    let (lane, _) = self.lane_of((request_id, data_stream_id));
                    self.may_use_reserve(context, lane, rank) && self.beats_granted(priority)
                }
                Level::Full => false,
            };
            if !is_next {
                break;
            }
            let Some(next) = self.room.waiting.pop() else {
                break;
            };
            if self.room.level == Level::Reserve {
                self.room.granted = Some(next);
            }
            self.unblock(context, output, next);
        }
        match self.room.level {
            Level::Open => self.room.to_check.clear(),
            Level::Reserve => self.share_room(context, output),
            Level::Full => {}
        }
    }

    // --- Priorities

    /// The subscriber has changed the request. For each of its streams, `update_rank` and
    /// `write_unsent` have to follow. Returns whether the priority is another one.
    pub(super) fn update_settings(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        settings: &TrackSettings,
    ) -> bool {
        let Some(request) = self.requests.get_mut(&request_id) else {
            return false;
        };
        let (subscriber, timeouts) = (settings.priority, settings.timeouts());
        let has_changed = std::mem::replace(&mut request.priority, subscriber) != subscriber;
        request.timeouts = timeouts;
        if has_changed {
            let lane = (request_id, None);
            self.waiting.set_subscriber_priority(lane, subscriber);
            self.room.waiting.set_subscriber_priority(lane, subscriber);
        }
        // Those that only wait in the transport.
        let sent = self.egress.data_streams();
        let sent: Vec<_> = sent
            .filter(|(_, sent)| sent.request_id == request_id)
            .map(|(stream_id, sent)| (stream_id, *sent))
            .collect();
        for (stream_id, sent) in sent {
            if has_changed && sent.priority.is_none() {
                set_priority(
                    context,
                    output,
                    stream_id,
                    (request_id, subscriber, sent.rank),
                );
            }
            self.check_sent_deadline(context, output, stream_id, sent, timeouts);
        }
        has_changed
    }

    /// `force`: the subscriber priority is another one.
    pub(super) fn update_rank(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        force: bool,
    ) {
        let (lane, subscriber) = self.lane_of(name);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        let new = rules.rank(stream);
        let old = std::mem::replace(&mut stream.rank, new);
        let (stream_id, flow) = (stream.stream_id, stream.flow);
        if old != new {
            let queue = match flow {
                Flow::WaitsForCredit => Some(&mut self.waiting),
                Flow::WaitsForRoom => Some(&mut self.room.waiting),
                Flow::Blocked | Flow::Unblocked => None,
            };
            if let Some(queue) = queue
                && queue.remove(lane, old, name.1)
            {
                queue.push(lane, subscriber, new, name.1);
            }
        }
        if (old != new || force)
            && let Some(stream_id) = stream_id
        {
            set_priority(context, output, stream_id, (name.0, subscriber, new));
        }
    }

    // --- The end of the session

    /// The transport takes nothing more. All requests have ended.
    pub(super) fn end(&mut self, output: &mut Output) {
        self.egress = EgressAckTracker::default();
        self.unsent = UnsentBytes::default();
        self.room = SendRoom::default();
        output.set_unsent(0);
    }

    #[cfg(test)]
    pub(super) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("served requests", self.requests.len()),
            ("data streams", self.by_stream.len()),
            ("waiting streams", self.waiting.len()),
            ("streams that wait for room", self.room.waiting.len()),
            ("privileged streams", self.room.leftovers()),
            ("unsent bytes", self.unsent.total()),
            ("cancelled streams", self.cancelled.len()),
        ]
    }

    #[cfg(test)]
    pub(super) fn unsent_bytes(&self) -> usize {
        self.unsent.total()
    }

    /// Adds up again what is counted as it goes.
    #[cfg(test)]
    pub(super) fn check(&self) {
        let mut lanes: BTreeMap<Lane, usize> = BTreeMap::new();
        let mut busy: BTreeMap<Lane, usize> = BTreeMap::new();
        let mut open = 0;
        for (request_id, request) in &self.requests {
            for (data_stream_id, stream) in &request.streams {
                let unsent = stream.unsent.iter().map(|unsent| unsent.data.len());
                assert_eq!(stream.unsent_bytes, unsent.sum());
                let lane = stream.lane(*request_id, *data_stream_id);
                *lanes.entry(lane).or_default() += stream.buffered();
                *busy.entry(lane).or_default() += usize::from(stream.is_busy);
                if let Some(stream_id) = stream.stream_id {
                    let name = (*request_id, *data_stream_id);
                    assert_eq!(self.by_stream(stream_id), Some(name));
                    open += 1;
                }
            }
        }
        assert_eq!(self.by_stream.len(), open);
        for (_, sent) in self.egress.data_streams() {
            *lanes.entry(sent.lane()).or_default() += (sent.handed - sent.written) as usize;
            *busy.entry(sent.lane()).or_default() += usize::from(sent.is_busy());
        }
        lanes.retain(|_, bytes| *bytes > 0);
        busy.retain(|_, count| *count > 0);
        assert_eq!(self.unsent.lanes(), lanes);
        assert_eq!(self.unsent.total(), lanes.values().sum());
        assert_eq!(self.room.busy, busy);
    }
}

/// The place of a subgroup at its start, and the timeouts of its track.
fn subgroup_rank(rules: SendRules<'_>, header: &SubgroupHeader) -> (StreamRank, DeliveryTimeouts) {
    let SendRules {
        settings,
        publisher,
        ..
    } = rules;
    let subgroup = subgroup_id(header.subgroup);
    let rank = publisher.rank(settings, header.group, subgroup, header.priority);
    (rank, publisher.timeouts)
}

fn set_priority(
    context: &Context,
    output: &mut Output,
    stream_id: StreamId,
    (request_id, subscriber, rank): (RequestId, u8, StreamRank),
) {
    let priority = to_send_priority(request_id, subscriber, rank);
    let action = TransportAction::SetPriority {
        stream_id,
        priority,
    };
    output.act(context, action);
}

fn to_send_priority(request_id: RequestId, subscriber: u8, rank: StreamRank) -> SendPriority {
    let (publisher, rank) = rank;
    SendPriority::Data {
        subscriber,
        publisher,
        request: request_id,
        rank,
    }
}

/// The transport has accepted `total` bytes. Returns how many of them are new.
fn accepted(handed: u64, written: &mut u64, total: u64) -> usize {
    let total = total.clamp(*written, handed);
    let new = total - std::mem::replace(written, total);
    usize::try_from(new).unwrap_or(usize::MAX)
}
