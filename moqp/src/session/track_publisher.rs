//! The data of a request that we serve: what the application writes.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Instant;

use bytes::{Bytes, BytesMut};

use super::bidi_stream_control::{Request, Track, TrackSettings};
use super::fill::RequestedFill;
use super::stream_publisher::{FetchStream, FilteredBegin, StreamPublisher, subgroup_id};
use super::{MoQSession, api_error};
use crate::codec::{EndOfRange, MoQObjectStreamWriter};
use crate::compat18::has_timeouts_per_subgroup;
use crate::delivery_timer::DeliveryTimeouts;
use crate::framer::{SubgroupHeader, write_datagram};
use crate::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::uni_stream_queue::StreamRank;
use crate::{
    AbsoluteLocation, DataStreamId, Error, Event, FillParameters, GroupOrder, MoQPublishError,
    MoQStatsEvent, ObjectHeader, ObjectStatus, PublishDone, RankInRequest, RequestId,
    ResetStreamErrorCode, SubscribeRange, TrackData, TrackItem, TrackProperties, TransportAction,
};

/// More than any subgroup or object header has, without the properties.
pub(super) const MAX_HEADER_BYTES: usize = 64;

#[derive(Debug, Default)]
pub(super) struct TrackPublisher {
    track_alias: u64,
    /// The largest location that we know of.
    pub(super) largest: Option<AbsoluteLocation>,
    default_priority: Option<u8>,
    default_group_order: Option<GroupOrder>,
    timeouts: DeliveryTimeouts,
    /// That we have opened.
    pub(super) stream_count: u64,
    /// That have not ended yet.
    pub(super) streams: BTreeMap<DataStreamId, StreamPublisher>,
    /// Waits for the end of `streams`. Nothing new starts.
    pub(super) publish_done: Option<PublishDone>,
    /// The SUBSCRIBE asks for it, and has no answer yet.
    pub(super) fill: Option<FillParameters>,
    pub(super) requested_fills: Vec<RequestedFill>,
    /// The Largest Object when the subscription began to deliver objects. At draft 18, a
    /// joining FETCH ends there.
    pub(super) joining_location: Option<AbsoluteLocation>,
    /// `None`: a subscription.
    pub(super) fetch: Option<FetchResponse>,
}

/// The one stream of a FETCH.
#[derive(Debug)]
pub(super) struct FetchResponse {
    group_order: GroupOrder,
    /// `None`: what is published decides.
    pub(super) range: Option<SubscribeRange>,
    has_begun: bool,
    /// Nothing more will be written.
    pub(super) has_ended: bool,
    /// Its end was a reset.
    pub(super) reset: Option<ResetStreamErrorCode>,
}

impl FetchResponse {
    pub(super) fn new(group_order: GroupOrder, range: Option<SubscribeRange>) -> Self {
        Self {
            group_order,
            range,
            has_begun: false,
            has_ended: false,
            reset: None,
        }
    }
}

impl TrackPublisher {
    pub(super) fn new(
        track_alias: u64,
        largest: Option<AbsoluteLocation>,
        properties: &TrackProperties,
    ) -> Self {
        Self {
            track_alias,
            largest,
            default_priority: properties.default_publisher_priority,
            default_group_order: properties.default_publisher_group_order,
            timeouts: DeliveryTimeouts::of_track(properties),
            joining_location: largest,
            ..Self::default()
        }
    }

    /// Waits for SUBSCRIBE_OK.
    pub(super) fn unanswered(fill: Option<FillParameters>) -> Self {
        Self {
            fill,
            ..Self::default()
        }
    }

    pub(super) fn for_fetch(fetch: FetchResponse) -> Self {
        Self {
            fetch: Some(fetch),
            ..Self::default()
        }
    }

    /// From FETCH_OK. The FETCH has a group order already.
    pub(super) fn set_properties(&mut self, properties: &TrackProperties) {
        self.default_priority = properties.default_publisher_priority;
    }

    /// Of the subscription.
    pub(super) fn group_order(&self, settings: &TrackSettings) -> GroupOrder {
        let order = settings.group_order.or(self.default_group_order);
        order.unwrap_or_default()
    }

    /// The place of a FETCH or fill stream, by the object that comes next.
    pub(super) fn rank_of_fetch(
        &self,
        fetch: &FetchStream,
        group: u64,
        priority: Option<u8>,
    ) -> StreamRank {
        let publisher = priority.or(self.default_priority);
        let rank = RankInRequest {
            fill_in_other_order: fetch.in_other_order,
            group: match fetch.group_order {
                GroupOrder::NewestFirst => u64::MAX - group,
                _ => group,
            },
            from_subscription: false,
            subgroup: 0,
        };
        (publisher.unwrap_or(DEFAULT_PUBLISHER_PRIORITY), rank)
    }

    /// The place of a subgroup among all of this subscription (5.1.2).
    pub(super) fn rank(
        &self,
        settings: &TrackSettings,
        group: u64,
        subgroup: Option<u64>,
        priority: Option<u8>,
    ) -> StreamRank {
        let publisher = priority.or(self.default_priority);
        let rank = RankInRequest {
            fill_in_other_order: false,
            group: match self.group_order(settings) {
                GroupOrder::NewestFirst => u64::MAX - group,
                _ => group,
            },
            from_subscription: true,
            subgroup: subgroup.unwrap_or(0),
        };
        (publisher.unwrap_or(DEFAULT_PUBLISHER_PRIORITY), rank)
    }
}

/// Whether an object may go out now.
fn check_object(request: &Request, header: &ObjectHeader) -> Result<(), Error> {
    if !request.settings.forward {
        return Err(api_error("the subscription is paused"));
    }
    let location = AbsoluteLocation::new(header.group, header.id);
    if !request.settings.range.contains(location) {
        return Err(api_error("the subscriber's filter leaves this object out"));
    }
    Ok(())
}

impl MoQSession {
    pub(super) fn on_track_data(&mut self, data: TrackData) -> Result<(), Error> {
        let TrackData { request_id, item } = data;
        if let Some(data_stream_id) = item.data_stream_id()
            && self
                .cancelled_streams
                .contains(&(request_id, data_stream_id))
        {
            return Ok(()); // The application cannot know it yet.
        }
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        let Track::Publisher(publisher) = &request.track else {
            return Err(api_error("the peer publishes this track, not we"));
        };
        // It has one stream, and nothing else.
        let is_for_fetch = !matches!(
            item,
            TrackItem::BeginSubgroup { .. }
                | TrackItem::BeginFill { .. }
                | TrackItem::Datagram { .. }
                | TrackItem::PublishDone(_)
        );
        if publisher.fetch.is_some() && !is_for_fetch {
            return Err(api_error("this item is not for a FETCH"));
        }
        // A PUBLISH needs no answer for that, and FETCH_OK may come after the data (3.2).
        if !request.accepted && !request.is_ours && publisher.fetch.is_none() {
            return Err(api_error("the SUBSCRIBE is not accepted yet"));
        }
        let is_new = matches!(
            item,
            TrackItem::BeginSubgroup { .. }
                | TrackItem::BeginFill { .. }
                | TrackItem::Datagram { .. }
                | TrackItem::PublishDone(_)
        );
        if is_new && publisher.publish_done.is_some() {
            return Err(Error::UnknownId); // It has ended for the application.
        }
        match item {
            TrackItem::BeginSubgroup {
                data_stream_id,
                group,
                subgroup,
                priority,
                options,
            } => {
                let header = SubgroupHeader {
                    track_alias: publisher.track_alias,
                    group,
                    subgroup,
                    priority,
                    options,
                    // Nobody knows yet whether an object will have some.
                    has_extensions: true,
                };
                self.begin_subgroup(request_id, data_stream_id, header)
            }
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                at,
            } => self.begin_object(request_id, data_stream_id, &header, length, at),
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => self.object_payload(request_id, data_stream_id, payload),
            TrackItem::EndOfSubgroup { data_stream_id } => {
                self.end_of_stream(request_id, data_stream_id, false)
            }
            TrackItem::EndOfFetch { data_stream_id } => {
                self.end_of_stream(request_id, data_stream_id, true)
            }
            TrackItem::Reset {
                data_stream_id,
                code,
            } => {
                self.send_stream(request_id, data_stream_id)?;
                if !self.fail_waiting_fill(request_id, data_stream_id, code) {
                    self.reset_data_stream(request_id, data_stream_id, code);
                }
                self.update_room();
                self.on_data_stream_sent(request_id);
                Ok(())
            }
            TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at,
            } => self.datagram(request_id, &header, &payload, last_in_group, at),
            TrackItem::PublishDone(done) => self.publish_done(request_id, done),
            TrackItem::BeginFill {
                data_stream_id,
                update,
            } => self.begin_fill(request_id, data_stream_id, update),
            TrackItem::BeginFetch { data_stream_id } => {
                self.begin_fetch(request_id, data_stream_id)
            }
            TrackItem::EndOfNonExistentRange {
                data_stream_id,
                end,
            } => self.end_of_range(request_id, data_stream_id, EndOfRange::NonExistent, end),
            TrackItem::EndOfUnknownRange {
                data_stream_id,
                end,
            } => self.end_of_range(request_id, data_stream_id, EndOfRange::Unknown, end),
            TrackItem::EndOfTimedOutRange {
                data_stream_id,
                end,
            } => self.end_of_range(request_id, data_stream_id, EndOfRange::TimedOut, end),
        }
    }

    pub(super) fn publisher(&mut self, request_id: RequestId) -> Option<&mut TrackPublisher> {
        match &mut self.requests.get_mut(&request_id)?.track {
            Track::Publisher(publisher) => Some(publisher),
            Track::Subscriber(_) | Track::Fetch(_) | Track::Status | Track::Namespaces(_) => None,
        }
    }

    /// One that the application has not ended.
    fn send_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<&mut StreamPublisher, Error> {
        self.publisher(request_id)
            .and_then(|publisher| publisher.streams.get_mut(&data_stream_id))
            .filter(|stream| !stream.fin)
            .ok_or(Error::UnknownId)
    }

    // --- Subgroups

    fn begin_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: SubgroupHeader,
    ) -> Result<(), Error> {
        let version = self.context.version();
        let has_room = self.has_room_for(MAX_HEADER_BYTES);
        let request = self.requests.get_mut(&request_id).ok_or(Error::UnknownId)?;
        if !request.settings.forward {
            return Err(api_error("the subscription is paused"));
        }
        let Track::Publisher(publisher) = &mut request.track else {
            return Err(Error::UnknownId);
        };
        if publisher.streams.contains_key(&data_stream_id) {
            return Err(Error::IdInUse);
        }
        if !has_room {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::subgroup(&mut buf, version, header);
        let subgroup = subgroup_id(header.subgroup);
        let rank = publisher.rank(&request.settings, header.group, subgroup, header.priority);
        let timeouts = publisher.timeouts;
        if !request.settings.range_filters.is_empty() {
            let stream = StreamPublisher::not_begun(writer, header, timeouts, rank);
            publisher.streams.insert(data_stream_id, stream);
            self.wait_for_first_object(request_id, data_stream_id);
            return Ok(());
        }
        let stream = StreamPublisher::new(writer, &header, buf.freeze(), timeouts, rank);
        self.add_stream(request_id, data_stream_id, stream);
        Ok(())
    }

    /// A new stream, with its header.
    pub(super) fn add_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        stream: StreamPublisher,
    ) {
        if let Some(publisher) = self.publisher(request_id) {
            let bytes = stream.buffered();
            let (lane, rank) = (stream.lane(request_id, data_stream_id), stream.rank);
            publisher.streams.insert(data_stream_id, stream);
            self.unsent_bytes.add(lane, rank, bytes);
            // A FETCH has its place only now.
            self.update_rank(request_id, data_stream_id, false);
            self.wait_for_credit(request_id, data_stream_id);
            self.open_waiting_streams();
            self.update_room();
        }
    }

    fn begin_fetch(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        let version = self.context.version();
        let has_room = self.has_room_for(MAX_HEADER_BYTES);
        let request = self.requests.get_mut(&request_id).ok_or(Error::UnknownId)?;
        let wire_id = request.wire_id;
        let range_filters = request.settings.range_filters.clone();
        let Track::Publisher(TrackPublisher {
            fetch: Some(fetch), ..
        }) = &mut request.track
        else {
            return Err(api_error("this item is only for a FETCH"));
        };
        if fetch.has_begun {
            return Err(api_error("a FETCH has one stream only"));
        }
        if !has_room {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        fetch.has_begun = true;
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::fetch(&mut buf, version, wire_id, fetch.group_order);
        let kind = FetchStream {
            is_fill: false,
            in_other_order: false,
            range: fetch.range,
            group_order: fetch.group_order,
            priority: None,
            reset: None,
        };
        let stream = StreamPublisher::for_fetch(writer, buf.freeze(), kind, range_filters);
        self.add_stream(request_id, data_stream_id, stream);
        Ok(())
    }

    /// Objects up to `end` are missing.
    fn end_of_range(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        kind: EndOfRange,
        end: AbsoluteLocation,
    ) -> Result<(), Error> {
        let now = self.context.now();
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        let Some(fetch) = &stream.fetch else {
            return Err(api_error("this item is only for a FETCH or a fill"));
        };
        if fetch.range.is_some_and(|range| !range.contains(end)) {
            return Err(api_error("the end is outside of what the subscriber wants"));
        }
        self.check_room(request_id, data_stream_id, 2 * MAX_HEADER_BYTES)?;
        let mut buf = BytesMut::new();
        let stream = self.send_stream(request_id, data_stream_id)?;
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
        self.push_unsent(request_id, data_stream_id, buf.freeze(), now);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    fn begin_object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: &ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        if stream.is_last {
            let reason = "an object after the end of the group";
            return Err(MoQPublishError::MalformedTrack(reason).into());
        }
        let fetch = stream.fetch;
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        let location = AbsoluteLocation::new(header.group, header.id);
        let mut header = Cow::Borrowed(header);
        match &fetch {
            None => check_object(request, &header)?,
            Some(fetch) if fetch.range.is_some_and(|range| !range.contains(location)) => {
                return Err(api_error(
                    "the object is outside of what the subscriber wants",
                ));
            }
            Some(_) => {
                // Here, each object has a priority. Before FETCH_OK, only the application knows
                // that of the track.
                if let Track::Publisher(publisher) = &request.track
                    && header.priority.is_none()
                    && request.accepted
                {
                    let priority = publisher.default_priority;
                    header.to_mut().priority = Some(priority.unwrap_or(DEFAULT_PUBLISHER_PRIORITY));
                }
            }
        }
        let header = &*header;
        let (passes, is_filtered) = self.check_range_filters(request_id, data_stream_id, header)?;
        let version = self.context.version();
        let has_timeouts = has_timeouts_per_subgroup(version);
        let mut buf = BytesMut::new();
        let mut begin = None;
        if passes {
            let stream = self.send_stream(request_id, data_stream_id)?;
            let headers = if stream.not_begun.is_some() { 2 } else { 1 };
            let additional = headers * MAX_HEADER_BYTES + header.extensions.len();
            self.check_room(request_id, data_stream_id, additional)?;
            let stream = self.send_stream(request_id, data_stream_id)?;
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
            self.begin_filtered(request_id, data_stream_id, begin);
        }
        let stream = self.send_stream(request_id, data_stream_id)?;
        stream.filtered_out = (!passes).then_some(location);
        stream.missing_payload = length;
        stream.is_last = header.status != ObjectStatus::Normal;
        let is_first = stream.object_at.replace(at).is_none();
        if is_first && stream.begins_with_first_object && has_timeouts {
            stream.timeouts.override_with(&header.extensions);
        }
        if fetch.is_some() {
            let old = (stream.group, stream.publisher_priority);
            let new = (header.group, header.priority);
            (stream.group, stream.publisher_priority) = new;
            if old != new {
                self.update_rank(request_id, data_stream_id, false);
            }
        } else {
            if stream.subgroup.is_none() {
                stream.subgroup = Some(header.id);
                self.update_rank(request_id, data_stream_id, false);
            }
            self.on_object_sent(request_id, header);
        }
        if passes {
            self.push_unsent(request_id, data_stream_id, buf.freeze(), at);
            if has_begun {
                self.wait_for_credit(request_id, data_stream_id);
                self.open_waiting_streams();
            }
            self.write_unsent(request_id, data_stream_id);
        }
        Ok(())
    }

    /// Whether the object passes the range filters, and whether there are any.
    fn check_range_filters(
        &self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: &ObjectHeader,
    ) -> Result<(bool, bool), Error> {
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        let Track::Publisher(publisher) = &request.track else {
            return Err(Error::UnknownId);
        };
        let stream = publisher.streams.get(&data_stream_id);
        let stream = stream.ok_or(Error::UnknownId)?;
        let filters = match stream.fetch {
            Some(_) => &stream.range_filters,
            None => &request.settings.range_filters,
        };
        let passes = filters.passes_object(header, publisher.default_priority);
        Ok((passes, !filters.is_empty()))
    }

    fn on_object_sent(&mut self, request_id: RequestId, header: &ObjectHeader) {
        if let Some(publisher) = self.publisher(request_id) {
            let location = AbsoluteLocation::new(header.group, header.id);
            publisher.largest = publisher.largest.max(Some(location));
        }
    }

    fn object_payload(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        payload: Bytes,
    ) -> Result<(), Error> {
        let len = payload.len();
        let stream = self.send_stream(request_id, data_stream_id)?;
        let (Some(missing), Some(at)) = (
            stream.missing_payload.checked_sub(len as u64),
            stream.object_at,
        ) else {
            return Err(api_error("more payload than the object has"));
        };
        if stream.filtered_out.is_some() {
            stream.missing_payload = missing;
            return Ok(());
        }
        self.check_room(request_id, data_stream_id, len)?;
        self.send_stream(request_id, data_stream_id)?
            .missing_payload = missing;
        self.push_unsent(request_id, data_stream_id, payload, at);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    fn end_of_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        of_fetch: bool,
    ) -> Result<(), Error> {
        let now = self.context.now();
        let stream = self.send_stream(request_id, data_stream_id)?;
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
            self.reset_data_stream(request_id, data_stream_id, ResetStreamErrorCode::CANCELLED);
            self.update_room();
            self.on_data_stream_sent(request_id);
            return Ok(());
        }
        stream.fin = true;
        stream.complete_at.get_or_insert(now);
        if let Some(publisher) = self.publisher(request_id)
            && let Some(fetch) = &mut publisher.fetch
        {
            fetch.has_ended = true;
        }
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    /// The application knows that no more objects will come, but may not have
    /// given us all of them.
    pub(super) fn subgroup_complete(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        at: Instant,
    ) -> Result<(), Error> {
        if self
            .cancelled_streams
            .contains(&(request_id, data_stream_id))
        {
            return Ok(()); // The application cannot know it yet.
        }
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.fetch.is_some() {
            return Err(api_error("only a subgroup can be complete"));
        }
        stream.complete_at.get_or_insert(at);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    /// One that still waits for credit is never opened, and does not count. The
    /// caller lets the others use the room (`update_room`).
    pub(super) fn reset_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
        if let Some(publisher) = self.publisher(request_id)
            && let Some(fetch) = &mut publisher.fetch
        {
            fetch.has_ended = true;
            fetch.reset = Some(code);
        }
        if let Some(stream) = self.take_stream(request_id, data_stream_id)
            && let Some(stream_id) = stream.stream_id
        {
            self.data_streams.remove(&stream_id);
            self.act(TransportAction::ResetStream { stream_id, code });
            self.stats(
                request_id,
                MoQStatsEvent::SubgroupReset {
                    data_stream_id,
                    code,
                },
            );
        }
    }

    // --- The end, not by the application

    /// The peer does not want this subgroup, or it is too old.
    pub(super) fn end_data_stream_early(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
        self.cancel_data_stream(request_id, data_stream_id, code);
        self.update_room();
        self.on_data_stream_sent(request_id);
    }

    fn cancel_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
        let is_open = self.send_stream(request_id, data_stream_id).is_ok();
        self.reset_data_stream(request_id, data_stream_id, code);
        if is_open {
            self.cancelled_streams.insert((request_id, data_stream_id));
            self.emit(Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                code,
            });
        }
    }

    /// Each of them has its own end, before that of the request.
    pub(super) fn cancel_data_streams(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        for data_stream_id in self.data_stream_ids(request_id) {
            self.cancel_data_stream(request_id, data_stream_id, code);
        }
        self.update_room();
    }

    /// The same, but the application knows.
    pub(super) fn drop_data_streams(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        for data_stream_id in self.data_stream_ids(request_id) {
            self.reset_data_stream(request_id, data_stream_id, code);
        }
        self.update_room();
    }

    pub(super) fn data_stream_ids(&mut self, request_id: RequestId) -> Vec<DataStreamId> {
        self.publisher(request_id)
            .map(|publisher| publisher.streams.keys().copied().collect())
            .unwrap_or_default()
    }

    // --- Datagrams

    /// Datagrams get lost, so one that cannot go out is dropped without an error.
    fn datagram(
        &mut self,
        request_id: RequestId,
        header: &ObjectHeader,
        payload: &Bytes,
        last_in_group: bool,
        at: Instant,
    ) -> Result<(), Error> {
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        check_object(request, header)?;
        let Track::Publisher(publisher) = &request.track else {
            return Err(Error::UnknownId);
        };
        let filters = &request.settings.range_filters;
        if !filters.passes_object(header, publisher.default_priority) {
            self.on_object_sent(request_id, header);
            return Ok(());
        }
        let is_on_wire = request.stream_id.is_some();
        let timeouts = publisher.timeouts.effective(request.settings.timeouts());
        let deadline = timeouts.datagram_deadline(at);
        let is_late = deadline.is_some_and(|deadline| deadline <= self.context.now());
        let mut buf = BytesMut::new();
        let alias = publisher.track_alias;
        write_datagram(&mut buf, alias, header, last_in_group, payload)?;
        self.on_object_sent(request_id, header);
        let fits = self.max_datagram_size.is_some_and(|size| buf.len() <= size);
        if is_on_wire && fits && !is_late {
            self.act(TransportAction::SendDatagram(buf.freeze()));
        } else {
            self.stats(request_id, MoQStatsEvent::DatagramDropped);
        }
        Ok(())
    }
}
