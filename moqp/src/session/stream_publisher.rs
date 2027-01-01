//! A data stream that we write: from credit to the last acknowledgement.
//!
//! What the application gives us waits here until the transport can take it, and
//! only a little of it waits in the transport. So a stream that becomes more
//! important can still overtake the others, and data that has become too old is
//! never sent.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use bytes::Bytes;

use super::MoQSession;
use super::bidi_stream_control::Track;
use crate::codec::MoQObjectStreamWriter;
use crate::delivery_timer::DeliveryTimeouts;
use crate::egress_ack_tracker::SentStream;
use crate::framer::SubgroupHeader;
use crate::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::timers::TimerId;
use crate::uni_stream_queue::{Lane, StreamRank, UniStreamQueue};
use crate::{
    AbsoluteLocation, DataStreamId, Error, Event, FlowControlState, GroupOrder, MoQPublishError,
    MoQStatsEvent, RangeFilters, RankInRequest, RequestId, ResetStreamErrorCode, SendPriority,
    StreamId, SubgroupIdFormat, SubscribeRange, TransportAction,
};

/// Bytes of one stream that wait in the transport, until it reports `Written`.
pub(crate) const MAX_IN_TRANSPORT: usize = 16 << 10;

/// A lane may open so many streams that wait for the network, however little credit there is.
const MIN_BUSY_STREAMS: usize = 16;

/// What a stream with a FETCH_HEADER has more than a subgroup.
#[derive(Debug, Clone, Copy)]
pub(super) struct FetchStream {
    pub(super) is_fill: bool,
    /// Than the subscription that it fills.
    pub(super) in_other_order: bool,
    /// Its objects. `None`: what is published decides.
    pub(super) range: Option<SubscribeRange>,
    pub(super) group_order: GroupOrder,
    /// Of the subscriber. `None`: that of the request.
    pub(super) priority: Option<u8>,
    /// The fill has failed, but the subscriber has to see that there was one (3.4.1).
    pub(super) reset: Option<ResetStreamErrorCode>,
}

/// How a subgroup goes out that has waited for an object that passes.
#[derive(Debug)]
pub(super) struct FilteredBegin {
    /// It has written the header and the object.
    pub(super) writer: MoQObjectStreamWriter,
    pub(super) encoded_header: Bytes,
    pub(super) contains_last_in_group: bool,
}

/// A stream that we write.
#[derive(Debug)]
pub(super) struct StreamPublisher {
    /// `None`: it waits for credit.
    pub(super) stream_id: Option<StreamId>,
    pub(super) group: u64,
    /// `None`: the first object will tell.
    pub(super) subgroup: Option<u64>,
    /// Of this subgroup. `None`: that of the track.
    pub(super) publisher_priority: Option<u8>,
    pub(super) rank: StreamRank,
    pub(super) writer: MoQObjectStreamWriter,
    /// Not handed to the transport yet.
    unsent: VecDeque<Unsent>,
    unsent_bytes: usize,
    /// Bytes that we handed to the transport,
    handed: u64,
    /// and those that it has accepted.
    written: u64,
    /// Of the object that was begun.
    pub(super) missing_payload: u64,
    /// When that object arrived. `None`: there was no object yet.
    pub(super) object_at: Option<Instant>,
    /// The first object of the stream is the first one of the subgroup.
    pub(super) begins_with_first_object: bool,
    /// The object that ends the group or the track is through.
    pub(super) is_last: bool,
    /// The application has ended it.
    pub(super) fin: bool,
    /// As the publisher sets them.
    pub(super) timeouts: DeliveryTimeouts,
    /// When all objects of the subgroup were known.
    pub(super) complete_at: Option<Instant>,
    /// `None`: a subgroup.
    pub(super) fetch: Option<FetchStream>,
    /// Of `fetch`. A subgroup has those of its subscription.
    pub(super) range_filters: RangeFilters,
    /// For range filters: the header of the subgroup, until an object passes.
    pub(super) not_begun: Option<SubgroupHeader>,
    /// We have told the subscriber that the stream has the last object of its group.
    pub(super) contains_last_in_group: bool,
    /// The latest object, if it did not pass. Its payload is `missing_payload` too.
    pub(super) filtered_out: Option<AbsoluteLocation>,
    flow: Flow,
    /// It counts in `SendRoom::busy`.
    is_busy: bool,
}

#[derive(Debug)]
struct Unsent {
    data: Bytes,
    /// When its object arrived. `None`: the header of the stream.
    at: Option<Instant>,
}

/// Whether the application may write. All but `Unblocked` are
/// `FlowControlState::Blocked` for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// In `waiting_streams`, or its request is not on the wire.
    WaitsForCredit,
    /// It has enough to send.
    Blocked,
    /// All streams together have. It is in `SendRoom::waiting`.
    WaitsForRoom,
    Unblocked,
}

/// Room for what all streams together have not sent yet.
#[derive(Debug, Default)]
pub(super) struct SendRoom {
    level: Level,
    pub(super) waiting: UniStreamQueue,
    /// The one that was unblocked although there is little room.
    granted: Option<(RequestId, DataStreamId)>,
    /// The same for those that were because their lane has less than its share.
    shared: BTreeMap<Lane, DataStreamId>,
    /// Lanes that may have become entitled to that.
    to_check: BTreeSet<Lane>,
    /// Streams that are open and have data that the transport has not accepted yet.
    busy: BTreeMap<Lane, usize>,
    /// One of them is not busy any more, so its lane may open another one.
    pub(super) may_open: bool,
}

impl SendRoom {
    fn wait(&mut self, lane: Lane, subscriber: u8, rank: StreamRank, data_stream_id: DataStreamId) {
        self.waiting.push(lane, subscriber, rank, data_stream_id);
        self.to_check.insert(lane);
    }

    /// The lane has less than before.
    fn check_later(&mut self, lane: Lane) {
        if !self.waiting.is_empty() {
            self.to_check.insert(lane);
        }
    }

    /// A stream has data to send, or has it no more.
    fn set_busy(&mut self, lane: Lane, was_busy: bool, is_busy: bool) {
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
    pub(super) fn total(&self) -> usize {
        self.total
    }

    fn of(&self, lane: Lane) -> usize {
        self.lanes.get(&lane).map_or(0, |lane| lane.bytes)
    }

    /// Nothing of the lane comes before this stream.
    fn is_first(&self, lane: Lane, rank: StreamRank) -> bool {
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

    fn remove(&mut self, lane: Lane, bytes: usize) {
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
enum Level {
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
fn high_water(limit: usize) -> usize {
    (limit / 2).max(1)
}

/// At this much, it goes on.
fn low_water(limit: usize) -> usize {
    limit / 4
}

/// While there is room, an item of any size fits. Otherwise a large one could
/// never be sent.
fn fits(buffered: usize, additional: usize, limit: usize) -> bool {
    buffered < high_water(limit) || buffered.saturating_add(additional) <= limit
}

/// `None`: the first object will tell.
pub(super) fn subgroup_id(format: SubgroupIdFormat) -> Option<u64> {
    match format {
        SubgroupIdFormat::Present(id) => Some(id),
        SubgroupIdFormat::Zero => Some(0),
        SubgroupIdFormat::FirstObject => None,
    }
}

impl StreamPublisher {
    /// Waits for credit, with its header.
    pub(super) fn new(
        writer: MoQObjectStreamWriter,
        header: &SubgroupHeader,
        encoded_header: Bytes,
        timeouts: DeliveryTimeouts,
        rank: StreamRank,
    ) -> Self {
        let unsent_bytes = encoded_header.len();
        Self {
            stream_id: None,
            group: header.group,
            subgroup: subgroup_id(header.subgroup),
            publisher_priority: header.priority,
            rank,
            writer,
            unsent: VecDeque::from([Unsent {
                data: encoded_header,
                at: None,
            }]),
            unsent_bytes,
            handed: 0,
            written: 0,
            missing_payload: 0,
            object_at: None,
            begins_with_first_object: header.options.begins_with_first_object
                || header.subgroup == SubgroupIdFormat::FirstObject,
            is_last: false,
            fin: false,
            timeouts,
            complete_at: None,
            fetch: None,
            range_filters: RangeFilters::default(),
            not_begun: None,
            contains_last_in_group: header.options.contains_last_in_group,
            filtered_out: None,
            flow: Flow::WaitsForCredit,
            is_busy: false,
        }
    }

    /// Without a header, until an object passes the range filters. The subscriber may never hear
    /// of it. Must go into `SendRoom::waiting`: the application may write as soon as there is
    /// room.
    pub(super) fn not_begun(
        writer: MoQObjectStreamWriter,
        header: SubgroupHeader,
        timeouts: DeliveryTimeouts,
        rank: StreamRank,
    ) -> Self {
        Self {
            unsent: VecDeque::new(),
            not_begun: Some(header),
            flow: Flow::WaitsForRoom,
            ..Self::new(writer, &header, Bytes::new(), timeouts, rank)
        }
    }

    /// The same for a FETCH or a fill.
    pub(super) fn for_fetch(
        writer: MoQObjectStreamWriter,
        encoded_header: Bytes,
        fetch: FetchStream,
        range_filters: RangeFilters,
    ) -> Self {
        let first = fetch.range.map(|range| match fetch.group_order {
            GroupOrder::NewestFirst => range.end.group,
            _ => range.start.group,
        });
        let unsent_bytes = encoded_header.len();
        let header = Unsent {
            data: encoded_header,
            at: None,
        };
        Self {
            stream_id: None,
            group: first.unwrap_or(0),
            subgroup: None,
            publisher_priority: None,
            rank: (
                DEFAULT_PUBLISHER_PRIORITY,
                RankInRequest::new(false, 0, false, 0),
            ),
            writer,
            unsent: VecDeque::from([header]),
            unsent_bytes,
            handed: 0,
            written: 0,
            missing_payload: 0,
            object_at: None,
            begins_with_first_object: false,
            is_last: false,
            fin: false,
            timeouts: DeliveryTimeouts::default(),
            complete_at: None,
            fetch: Some(fetch),
            range_filters,
            not_begun: None,
            contains_last_in_group: false,
            filtered_out: None,
            flow: Flow::WaitsForCredit,
            is_busy: false,
        }
    }

    /// The header with which the stream begins now, if it has not begun. `is_filtered`: the
    /// objects that are still to come may be left out too.
    pub(super) fn header_from_here(&self, is_filtered: bool) -> Option<SubgroupHeader> {
        let mut header = self.not_begun?;
        if self.object_at.is_some() {
            // The first object was left out.
            header.options.begins_with_first_object = false;
            if let (SubgroupIdFormat::FirstObject, Some(id)) = (header.subgroup, self.subgroup) {
                header.subgroup = SubgroupIdFormat::Present(id);
            }
        }
        if is_filtered {
            // The subscriber would take the last object that it gets for that of the group.
            header.options.contains_last_in_group = false;
        }
        Some(header)
    }

    pub(super) fn is_fill(&self) -> bool {
        self.fetch.is_some_and(|fetch| fetch.is_fill)
    }

    /// Of the subscriber, if it is another one than that of the request.
    fn own_priority(&self) -> Option<u8> {
        self.fetch.and_then(|fetch| fetch.priority)
    }

    pub(super) fn lane(&self, request_id: RequestId, data_stream_id: DataStreamId) -> Lane {
        (request_id, self.own_priority().map(|_| data_stream_id))
    }

    /// A fill that failed before it had credit. Only its header is left.
    fn fail_later(&mut self, code: ResetStreamErrorCode) -> usize {
        let before = self.unsent_bytes;
        self.unsent.truncate(1);
        self.unsent_bytes = self.unsent.iter().map(|unsent| unsent.data.len()).sum();
        self.missing_payload = 0;
        self.fin = true;
        if let Some(fetch) = &mut self.fetch {
            fetch.reset = Some(code);
        }
        before - self.unsent_bytes
    }

    fn in_transport(&self) -> usize {
        usize::try_from(self.handed - self.written).unwrap_or(usize::MAX)
    }

    /// Accepted from the application, but not yet by the transport.
    pub(super) fn buffered(&self) -> usize {
        self.unsent_bytes + self.in_transport()
    }

    /// `None`: it can wait for ever.
    fn deadline(&self, timeouts: DeliveryTimeouts) -> Option<Instant> {
        // The next object to go out is the oldest one.
        let next_object = self.unsent.iter().find_map(|unsent| unsent.at);
        let object = next_object.and_then(|at| timeouts.object_deadline(at));
        let subgroup = self
            .complete_at
            .and_then(|at| timeouts.subgroup_deadline(at));
        object.into_iter().chain(subgroup).min()
    }
}

impl MoQSession {
    fn stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Option<&mut StreamPublisher> {
        let publisher = self.requests.publisher(request_id)?;
        publisher.streams.get_mut(&data_stream_id)
    }

    fn subscriber_priority(&self, request_id: RequestId) -> u8 {
        let request = self.requests.get(request_id);
        request.map_or(u8::MAX, |request| request.settings.priority)
    }

    /// The lane of the stream in the queues, and its subscriber priority.
    fn lane_of(&mut self, request_id: RequestId, data_stream_id: DataStreamId) -> (Lane, u8) {
        let of_request = self.subscriber_priority(request_id);
        match self.stream(request_id, data_stream_id) {
            Some(stream) => (
                stream.lane(request_id, data_stream_id),
                stream.own_priority().unwrap_or(of_request),
            ),
            None => ((request_id, None), of_request),
        }
    }

    fn emit_flow(&mut self, stream: (RequestId, DataStreamId), state: FlowControlState) {
        self.output.emit_flow(&self.context, stream, state);
    }

    // --- Credit

    /// Streams wait for credit only when their request is on the wire: the peer
    /// could not do anything with them before.
    pub(super) fn wait_for_credit(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let (lane, subscriber) = self.lane_of(request_id, data_stream_id);
        let request = self.requests.get(request_id);
        if request.is_some_and(|request| request.stream.stream_id().is_some())
            && let Some(stream) = self.stream(request_id, data_stream_id)
            && stream.stream_id.is_none()
            && stream.not_begun.is_none()
        {
            let rank = stream.rank;
            self.waiting_streams
                .push(lane, subscriber, rank, data_stream_id);
        }
    }

    /// It gets no credit yet, but the application may write as soon as there is room.
    pub(super) fn wait_for_first_object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) {
        let (lane, subscriber) = self.lane_of(request_id, data_stream_id);
        if let Some(stream) = self.stream(request_id, data_stream_id) {
            let rank = stream.rank;
            self.send_room.wait(lane, subscriber, rank, data_stream_id);
        }
        self.update_room();
    }

    /// The first object passes. Must be followed by that object, and `wait_for_credit`.
    pub(super) fn begin_filtered(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        begin: FilteredBegin,
    ) {
        let (lane, _) = self.lane_of(request_id, data_stream_id);
        let Some(stream) = self.stream(request_id, data_stream_id) else {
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
        self.unsent_bytes.add(lane, rank, len);
        self.leave_room(lane, rank, data_stream_id);
        if was_unblocked {
            self.emit_flow((request_id, data_stream_id), FlowControlState::Blocked);
        }
    }

    /// The most important ones first, as far as there is credit. The control
    /// stream goes before all of them.
    pub(super) fn open_waiting_streams(&mut self) {
        while self.control.is_open()
            && self.credit.uni() > 0
            && let Some((request_id, data_stream_id)) = {
                // Streams that are open and wait for the network use up the credit, so others
                // could not begin any. Who has more of them than there is credit has enough.
                let limit = usize::try_from(self.credit.uni()).unwrap_or(usize::MAX);
                let limit = limit.max(MIN_BUSY_STREAMS);
                let busy = &self.send_room.busy;
                self.waiting_streams
                    .pop_if(|lane| busy.get(&lane).is_none_or(|count| *count < limit))
            }
        {
            // It may be too late already. Then it is never opened.
            if !self.check_deadline(request_id, data_stream_id) {
                self.open_data_stream(request_id, data_stream_id);
            }
        }
    }

    fn open_data_stream(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let (_, subscriber) = self.lane_of(request_id, data_stream_id);
        if self.stream(request_id, data_stream_id).is_none() {
            return;
        }
        let Some(stream_id) = self.credit.open_uni() else {
            return;
        };
        let Some(publisher) = self.requests.publisher(request_id) else {
            return;
        };
        let Some(stream) = publisher.streams.get_mut(&data_stream_id) else {
            return;
        };
        stream.stream_id = Some(stream_id);
        stream.flow = Flow::Blocked;
        let priority = to_send_priority(request_id, subscriber, stream.rank);
        let fetch = stream.fetch;
        publisher.stream_count += 1;
        self.data_streams
            .insert(stream_id, (request_id, data_stream_id));
        self.act(TransportAction::CreateUniStream {
            stream_id,
            priority,
        });
        self.stats(
            request_id,
            match fetch {
                Some(_) => MoQStatsEvent::FetchBegin,
                None => MoQStatsEvent::SubscriptionStreamOpened { data_stream_id },
            },
        );
        self.write_unsent(request_id, data_stream_id);
        if let Some(code) = fetch.and_then(|fetch| fetch.reset) {
            self.reset_data_stream(request_id, data_stream_id, code);
            self.update_room();
            self.on_data_stream_sent(request_id);
        }
    }

    // --- Writing

    /// Whether this many more bytes can wait. If not, nothing has changed, and
    /// the application may try again after the next `Unblocked`.
    pub(super) fn check_room(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        additional: usize,
    ) -> Result<(), Error> {
        let limits = self.context.settings().buffering_thresholds;
        let Some(stream) = self.stream(request_id, data_stream_id) else {
            return Err(Error::UnknownId);
        };
        let is_unblocked = stream.flow == Flow::Unblocked;
        if !fits(stream.buffered(), additional, limits.per_stream_send) {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        if fits(
            self.unsent_bytes.total(),
            additional,
            limits.per_session_send,
        ) {
            return Ok(());
        }
        if is_unblocked {
            self.wait_for_room(request_id, data_stream_id);
        }
        self.send_room.level = Level::Full;
        Err(MoQPublishError::TooFarBehind.into())
    }

    /// Whether one more stream can wait for credit.
    pub(super) fn has_room_for(&self, header: usize) -> bool {
        let limit = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_send;
        fits(self.unsent_bytes.total(), header, limit)
    }

    /// `at`: when its object arrived. Must be followed by `write_unsent`.
    pub(super) fn push_unsent(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        data: Bytes,
        at: Instant,
    ) {
        let len = data.len();
        if len > 0
            && let Some(stream) = self.stream(request_id, data_stream_id)
        {
            stream.unsent.push_back(Unsent { data, at: Some(at) });
            stream.unsent_bytes += len;
            let (lane, rank) = (stream.lane(request_id, data_stream_id), stream.rank);
            self.unsent_bytes.add(lane, rank, len);
        }
    }

    /// As much as the transport can take. Also ends the stream, if the
    /// application has, and takes care of timeouts and flow control.
    pub(super) fn write_unsent(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let limit = self.context.settings().buffering_thresholds.per_stream_send;
        let limit = high_water(limit).min(MAX_IN_TRANSPORT);
        loop {
            // Each object is checked before it goes to the transport.
            if self.check_deadline(request_id, data_stream_id) {
                return;
            }
            let Some(stream) = self.stream(request_id, data_stream_id) else {
                return;
            };
            let Some(stream_id) = stream.stream_id else {
                break;
            };
            let room = limit.saturating_sub(stream.in_transport());
            let Some(next) = stream.unsent.front_mut() else {
                if stream.fin && stream.fetch.is_none_or(|fetch| fetch.reset.is_none()) {
                    return self.finish_data_stream(request_id, data_stream_id, stream_id);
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
            self.act(TransportAction::WriteStreamData {
                stream_id,
                data,
                fin: false,
            });
        }
        self.update_flow_control(request_id, data_stream_id);
    }

    fn finish_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        stream_id: StreamId,
    ) {
        self.act(TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::new(),
            fin: true,
        });
        let subscriber = self.subscriber_timeouts(request_id);
        self.data_streams.remove(&stream_id);
        let Some(stream) = self.take_stream(request_id, data_stream_id) else {
            return;
        };
        // What the transport still holds counts on.
        let lane = stream.lane(request_id, data_stream_id);
        self.unsent_bytes
            .add(lane, stream.rank, stream.in_transport());
        self.send_room
            .set_busy(lane, false, stream.in_transport() > 0);
        let sent = SentStream {
            request_id,
            data_stream_id,
            priority: stream.own_priority(),
            rank: stream.rank,
            handed: stream.handed,
            written: stream.written,
            timeouts: stream.timeouts,
            complete_at: stream.complete_at.unwrap_or(self.context.now()),
        };
        self.track_egress(stream_id, Some(sent));
        self.check_sent_deadline(stream_id, sent, subscriber);
        self.stats(
            request_id,
            match stream.fetch {
                Some(_) => MoQStatsEvent::FetchEnd,
                None => MoQStatsEvent::SubscriptionStreamClosed { data_stream_id },
            },
        );
        self.update_room();
        self.on_data_stream_sent(request_id);
    }

    /// The end of the request may have waited for it.
    pub(super) fn on_data_stream_sent(&mut self, request_id: RequestId) {
        self.send_publish_done(request_id);
        self.check_fetch_sent(request_id);
    }

    /// Keeps a fill that waits for credit, because the subscriber has to see that it failed.
    /// `false`: it can go.
    pub(super) fn fail_waiting_fill(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) -> bool {
        let Some(stream) = self.stream(request_id, data_stream_id) else {
            return false;
        };
        if !stream.is_fill() || stream.stream_id.is_some() {
            return false;
        }
        let bytes = stream.fail_later(code);
        let lane = stream.lane(request_id, data_stream_id);
        self.unsent_bytes.remove(lane, bytes);
        true
    }

    /// The stream leaves all books but `data_streams`.
    pub(super) fn take_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Option<StreamPublisher> {
        let publisher = self.requests.publisher(request_id)?;
        let stream = publisher.streams.remove(&data_stream_id)?;
        let lane = stream.lane(request_id, data_stream_id);
        self.unsent_bytes.remove(lane, stream.buffered());
        self.send_room.set_busy(lane, stream.is_busy, false);
        self.waiting_streams
            .remove(lane, stream.rank, data_stream_id);
        self.leave_room(lane, stream.rank, data_stream_id);
        self.output
            .cancel(TimerId::DataStream(request_id, data_stream_id));
        Some(stream)
    }

    #[cfg(test)]
    pub(super) fn check_unsent_bytes(&self) {
        let mut lanes: BTreeMap<Lane, usize> = BTreeMap::new();
        let mut busy: BTreeMap<Lane, usize> = BTreeMap::new();
        for (request_id, request) in self.requests.iter() {
            let Track::Publisher(publisher) = &request.track else {
                continue;
            };
            for (data_stream_id, stream) in &publisher.streams {
                let unsent = stream.unsent.iter().map(|unsent| unsent.data.len());
                assert_eq!(stream.unsent_bytes, unsent.sum());
                let lane = stream.lane(request_id, *data_stream_id);
                *lanes.entry(lane).or_default() += stream.buffered();
                *busy.entry(lane).or_default() += usize::from(stream.is_busy);
                let names = stream.stream_id.map(|id| self.data_streams.get(&id));
                let names = names.map(|names| *names.unwrap());
                assert!(names.is_none_or(|it| it == (request_id, *data_stream_id)));
            }
        }
        for (_, sent) in self.egress.data_streams() {
            *lanes.entry(sent.lane()).or_default() += (sent.handed - sent.written) as usize;
            *busy.entry(sent.lane()).or_default() += usize::from(sent.is_busy());
        }
        lanes.retain(|_, bytes| *bytes > 0);
        busy.retain(|_, count| *count > 0);
        let counted = self.unsent_bytes.lanes.iter();
        let counted: BTreeMap<_, _> = counted.map(|(lane, it)| (*lane, it.bytes)).collect();
        assert_eq!(counted, lanes);
        assert_eq!(self.unsent_bytes.total, lanes.values().sum());
        assert_eq!(self.send_room.busy, busy);
    }

    // --- What the transport reports

    pub(super) fn on_written(&mut self, stream_id: StreamId, total: u64) {
        if let Some(&(request_id, data_stream_id)) = self.data_streams.get(&stream_id) {
            if let Some(stream) = self.stream(request_id, data_stream_id) {
                let written = accepted(stream.handed, &mut stream.written, total);
                let lane = stream.lane(request_id, data_stream_id);
                self.unsent_bytes.remove(lane, written);
                self.send_room.check_later(lane);
                self.write_unsent(request_id, data_stream_id);
            }
        } else if let Some(sent) = self.egress.data_stream(stream_id) {
            let was_busy = sent.is_busy();
            let written = accepted(sent.handed, &mut sent.written, total);
            let lane = sent.lane();
            self.send_room.set_busy(lane, was_busy, sent.is_busy());
            self.unsent_bytes.remove(lane, written);
            self.send_room.check_later(lane);
            self.update_room();
        } else if let Some(request_id) = self.requests.by_stream(stream_id)
            && let Some(request) = self.requests.get_mut(request_id)
        {
            request.stream.on_written(total);
        }
    }

    /// A stream has a FIN, and the peer has not acknowledged it yet.
    pub(super) fn track_egress(&mut self, stream_id: StreamId, stream: Option<SentStream>) {
        if let Some((stream_id, stream)) = self.egress.on_write(stream_id, stream) {
            self.release_sent(stream_id, stream);
        }
    }

    /// The peer has acknowledged all of a stream.
    pub(super) fn on_finished(&mut self, stream_id: StreamId) {
        if let Some(sent) = self.on_write_complete(stream_id)
            && self.context.settings().events.delivery
        {
            let event = Event::Delivered {
                request_id: sent.request_id,
                data_stream_id: sent.data_stream_id,
                latency: self
                    .context
                    .now()
                    .saturating_duration_since(sent.complete_at),
            };
            self.output.emit_optional(&self.context, event);
        }
    }

    /// Nothing of the stream is under way any more. Returns what it was, if it
    /// was a data stream.
    pub(super) fn on_write_complete(&mut self, stream_id: StreamId) -> Option<SentStream> {
        let stream = self.egress.on_write_complete(stream_id);
        self.release_sent(stream_id, stream);
        stream
    }

    fn release_sent(&mut self, stream_id: StreamId, stream: Option<SentStream>) {
        if let Some(stream) = stream {
            self.output.cancel(TimerId::Delivery(stream_id));
            let written = accepted(stream.handed, &mut { stream.written }, u64::MAX);
            self.unsent_bytes.remove(stream.lane(), written);
            self.send_room
                .set_busy(stream.lane(), stream.is_busy(), false);
            self.send_room.check_later(stream.lane());
            self.update_room();
        }
    }

    // --- Timeouts

    fn subscriber_timeouts(&self, request_id: RequestId) -> DeliveryTimeouts {
        let request = self.requests.get(request_id);
        request.map_or_else(DeliveryTimeouts::default, |request| {
            request.settings.timeouts()
        })
    }

    /// Ends a stream whose data is too old, or sets the timer for that. `true`:
    /// the stream has ended.
    fn check_deadline(&mut self, request_id: RequestId, data_stream_id: DataStreamId) -> bool {
        let subscriber = self.subscriber_timeouts(request_id);
        let now = self.context.now();
        let Some(stream) = self.stream(request_id, data_stream_id) else {
            return true;
        };
        if stream.fetch.is_some() {
            return false; // Delivery timeouts are not for a FETCH.
        }
        let deadline = stream.deadline(stream.timeouts.effective(subscriber));
        if deadline.is_some_and(|deadline| deadline <= now) {
            let code = ResetStreamErrorCode::DELIVERY_TIMEOUT;
            self.end_data_stream_early(request_id, data_stream_id, code);
            return true;
        }
        let timer = TimerId::DataStream(request_id, data_stream_id);
        self.output.arm_at(timer, deadline);
        false
    }

    pub(super) fn on_data_stream_timeout(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) {
        self.check_deadline(request_id, data_stream_id);
    }

    /// After the FIN, only the timeout of the subgroup counts: until the peer has
    /// acknowledged all of it.
    fn check_sent_deadline(
        &mut self,
        stream_id: StreamId,
        sent: SentStream,
        subscriber: DeliveryTimeouts,
    ) {
        let timeouts = sent.timeouts.effective(subscriber);
        let deadline = timeouts.subgroup_deadline(sent.complete_at);
        if deadline.is_some_and(|deadline| deadline <= self.context.now()) {
            self.on_delivery_timeout(stream_id);
        } else {
            self.output.arm_at(TimerId::Delivery(stream_id), deadline);
        }
    }

    /// The peer has not acknowledged a whole subgroup in time. For the
    /// application the stream has ended before.
    pub(super) fn on_delivery_timeout(&mut self, stream_id: StreamId) {
        let code = ResetStreamErrorCode::DELIVERY_TIMEOUT;
        self.reset_sent_stream(stream_id, code);
        self.check_for_close_on_drain();
    }

    /// One that has a FIN already. `false`: it is no data stream.
    pub(super) fn reset_sent_stream(
        &mut self,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) -> bool {
        let Some(sent) = self.on_write_complete(stream_id) else {
            return false;
        };
        self.act(TransportAction::ResetStream { stream_id, code });
        self.stats_after_end(
            sent.request_id,
            MoQStatsEvent::SubgroupReset {
                data_stream_id: sent.data_stream_id,
                code,
            },
        );
        true
    }

    // --- Flow control

    /// After anything that changes how much waits.
    fn update_flow_control(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let limit = self.context.settings().buffering_thresholds.per_stream_send;
        // First, because the stream itself may be what fills the session.
        self.update_level();
        let (level, granted) = (self.send_room.level, self.send_room.granted);
        let this = (request_id, data_stream_id);
        let Some(stream) = self.stream(request_id, data_stream_id) else {
            return;
        };
        let (buffered, rank) = (stream.buffered(), stream.rank);
        let lane = stream.lane(request_id, data_stream_id);
        let is_busy = stream.stream_id.is_some() && buffered > 0;
        let was_busy = std::mem::replace(&mut stream.is_busy, is_busy);
        if stream.fin {
            // The application does not write any more, so it needs no room.
            if stream.flow != Flow::WaitsForCredit {
                stream.flow = Flow::Blocked;
                self.leave_room(lane, rank, data_stream_id);
            }
        } else if stream.flow == Flow::Unblocked && buffered >= high_water(limit) {
            stream.flow = Flow::Blocked;
            self.leave_room(lane, rank, data_stream_id);
            self.emit_flow(this, FlowControlState::Blocked);
        } else if stream.flow == Flow::Unblocked && level != Level::Open {
            let (_, subscriber) = self.lane_of(request_id, data_stream_id);
            let priority = to_send_priority(request_id, subscriber, rank);
            let may_use_reserve = self.may_use_reserve(lane, rank);
            let is_granted = granted == Some(this);
            if may_use_reserve
                && (is_granted || level == Level::Reserve && self.beats_granted(priority))
            {
                self.send_room.granted = Some(this);
            } else if level == Level::Reserve
                && self.unsent_bytes.of(lane) < self.share()
                && self.beats_shared(lane, rank, data_stream_id)
            {
                self.send_room.shared.insert(lane, data_stream_id);
            } else {
                self.wait_for_room(request_id, data_stream_id);
            }
        } else if stream.flow == Flow::Blocked && buffered <= low_water(limit) {
            stream.flow = Flow::WaitsForRoom;
            let (lane, subscriber) = self.lane_of(request_id, data_stream_id);
            self.send_room.wait(lane, subscriber, rank, data_stream_id);
        }
        self.send_room.set_busy(lane, was_busy, is_busy);
        self.update_room();
    }

    /// An unblocked stream has to stop, because the session is full.
    fn wait_for_room(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let (lane, subscriber) = self.lane_of(request_id, data_stream_id);
        let Some(stream) = self.stream(request_id, data_stream_id) else {
            return;
        };
        stream.flow = Flow::WaitsForRoom;
        let rank = stream.rank;
        self.leave_room(lane, rank, data_stream_id);
        self.send_room.wait(lane, subscriber, rank, data_stream_id);
        self.emit_flow((request_id, data_stream_id), FlowControlState::Blocked);
    }

    fn leave_room(&mut self, lane: Lane, rank: StreamRank, data_stream_id: DataStreamId) {
        self.send_room.waiting.remove(lane, rank, data_stream_id);
        if self.send_room.granted == Some((lane.0, data_stream_id)) {
            self.send_room.granted = None;
        }
        if self.send_room.shared.get(&lane) == Some(&data_stream_id) {
            self.send_room.shared.remove(&lane);
        }
        self.send_room.check_later(lane);
    }

    /// How much more the whole session may have.
    fn free(&self) -> usize {
        let limit = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_send;
        limit.saturating_sub(self.unsent_bytes.total())
    }

    /// A lane that has as much as is free gets nothing out of the reserve. Otherwise equal streams
    /// would take turns until nothing is left of it, and then nobody could go on. But what comes
    /// before the rest of its lane, like the newest group, must not wait for that rest.
    fn may_use_reserve(&self, lane: Lane, rank: StreamRank) -> bool {
        let limit = if self.unsent_bytes.is_first(lane, rank) {
            self.free().saturating_mul(3)
        } else {
            self.free()
        };
        self.unsent_bytes.of(lane) < limit
    }

    /// What a lane may have while others fill the session. Otherwise one with a single stream,
    /// which has a limit of its own, would get less of the network than one with many. It
    /// becomes less when many lanes need it, and leaves something for the most important
    /// stream.
    fn share(&self) -> usize {
        self.free() / 64
    }

    /// Whether a stream is the one that uses the share of its lane, or comes before it.
    fn beats_shared(&mut self, lane: Lane, rank: StreamRank, data_stream_id: DataStreamId) -> bool {
        let Some(&shared) = self.send_room.shared.get(&lane) else {
            return true;
        };
        let stream = self.stream(lane.0, shared);
        shared == data_stream_id || stream.is_none_or(|stream| rank < stream.rank)
    }

    /// Unblocks a stream of each lane that has little, although the session has much.
    fn share_room(&mut self) {
        for lane in std::mem::take(&mut self.send_room.to_check) {
            if self.unsent_bytes.of(lane) <= self.share() / 2
                && let Some((rank, data_stream_id)) = self.send_room.waiting.first_of(lane)
                && self.beats_shared(lane, rank, data_stream_id)
                && self.send_room.waiting.pop_first_of(lane)
            {
                self.send_room.shared.insert(lane, data_stream_id);
                self.unblock((lane.0, data_stream_id));
            }
        }
    }

    fn unblock(&mut self, stream: (RequestId, DataStreamId)) {
        if let Some(publisher) = self.stream(stream.0, stream.1) {
            publisher.flow = Flow::Unblocked;
            self.emit_flow(stream, FlowControlState::Unblocked);
        }
    }

    /// Whether a stream is more important than the one that has the rest of the
    /// room. If they are equal, it has to wait for its turn.
    fn beats_granted(&mut self, priority: SendPriority) -> bool {
        let Some((request_id, data_stream_id)) = self.send_room.granted else {
            return true;
        };
        let (_, subscriber) = self.lane_of(request_id, data_stream_id);
        let granted = self.stream(request_id, data_stream_id);
        granted
            .is_none_or(|granted| priority < to_send_priority(request_id, subscriber, granted.rank))
    }

    fn update_level(&mut self) {
        let limit = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_send;
        let bytes = self.unsent_bytes.total();
        let before = self.send_room.level;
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
        self.send_room.level = level;
        if (before == Level::Open) != (level == Level::Open) {
            self.emit_buffered();
        }
    }

    /// Unblocks those that there is room for.
    pub(super) fn update_room(&mut self) {
        self.update_level();
        if self.send_room.level == Level::Open {
            self.send_room.granted = None;
            self.send_room.shared.clear();
        }
        if self.send_room.waiting.is_empty() {
            return;
        }
        while let Some((subscriber, rank, request_id, data_stream_id)) =
            self.send_room.waiting.peek()
        {
            let priority = to_send_priority(request_id, subscriber, rank);
            let is_next = match self.send_room.level {
                Level::Open => true,
                Level::Reserve => {
                    let (lane, _) = self.lane_of(request_id, data_stream_id);
                    self.may_use_reserve(lane, rank) && self.beats_granted(priority)
                }
                Level::Full => false,
            };
            if !is_next {
                break;
            }
            let Some(next) = self.send_room.waiting.pop() else {
                break;
            };
            if self.send_room.level == Level::Reserve {
                self.send_room.granted = Some(next);
            }
            self.unblock(next);
        }
        match self.send_room.level {
            Level::Open => self.send_room.to_check.clear(),
            Level::Reserve => self.share_room(),
            Level::Full => {}
        }
    }

    // --- Priorities

    /// The subscriber has changed the subscription.
    pub(super) fn on_settings_changed(&mut self, request_id: RequestId, old_priority: u8) {
        let subscriber = self.subscriber_priority(request_id);
        let has_changed = subscriber != old_priority;
        if has_changed {
            let lane = (request_id, None);
            self.waiting_streams
                .set_subscriber_priority(lane, subscriber);
            self.send_room
                .waiting
                .set_subscriber_priority(lane, subscriber);
        }
        // Those that only wait in the transport.
        let sent = self.egress.data_streams();
        let sent: Vec<_> = sent
            .filter(|(_, sent)| sent.request_id == request_id)
            .map(|(stream_id, sent)| (stream_id, *sent))
            .collect();
        let timeouts = self.subscriber_timeouts(request_id);
        for (stream_id, sent) in sent {
            if has_changed && sent.priority.is_none() {
                self.set_priority(stream_id, request_id, subscriber, sent.rank);
            }
            self.check_sent_deadline(stream_id, sent, timeouts);
        }
        for data_stream_id in self.data_stream_ids(request_id) {
            self.update_rank(request_id, data_stream_id, has_changed);
            // The timeouts may be shorter now.
            self.write_unsent(request_id, data_stream_id);
        }
    }

    /// `force`: the subscriber priority is another one.
    pub(super) fn update_rank(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        force: bool,
    ) {
        let (lane, subscriber) = self.lane_of(request_id, data_stream_id);
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        let Track::Publisher(publisher) = &mut request.track else {
            return;
        };
        let Some(stream) = publisher.streams.get(&data_stream_id) else {
            return;
        };
        let new = match &stream.fetch {
            Some(fetch) => publisher.rank_of_fetch(fetch, stream.group, stream.publisher_priority),
            None => publisher.rank(
                &request.settings,
                stream.group,
                stream.subgroup,
                stream.publisher_priority,
            ),
        };
        let Some(stream) = publisher.streams.get_mut(&data_stream_id) else {
            return;
        };
        let old = std::mem::replace(&mut stream.rank, new);
        let (stream_id, flow) = (stream.stream_id, stream.flow);
        if old != new {
            let queue = match flow {
                Flow::WaitsForCredit => Some(&mut self.waiting_streams),
                Flow::WaitsForRoom => Some(&mut self.send_room.waiting),
                Flow::Blocked | Flow::Unblocked => None,
            };
            if let Some(queue) = queue
                && queue.remove(lane, old, data_stream_id)
            {
                queue.push(lane, subscriber, new, data_stream_id);
            }
        }
        if (old != new || force)
            && let Some(stream_id) = stream_id
        {
            self.set_priority(stream_id, request_id, subscriber, new);
        }
    }

    fn set_priority(
        &mut self,
        stream_id: StreamId,
        request_id: RequestId,
        subscriber: u8,
        rank: StreamRank,
    ) {
        self.act(TransportAction::SetPriority {
            stream_id,
            priority: to_send_priority(request_id, subscriber, rank),
        });
    }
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
