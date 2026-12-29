//! The data of a subscription that we serve: what the application writes.

use std::collections::BTreeMap;
use std::time::Instant;

use bytes::{Bytes, BytesMut};

use super::bidi_stream_control::{Request, Track, TrackSettings};
use super::stream_publisher::{StreamPublisher, subgroup_id};
use super::{MoQSession, api_error};
use crate::compat18::has_timeouts_per_subgroup;
use crate::moq_codec::MoQObjectStreamWriter;
use crate::moq_delivery_timer::DeliveryTimeouts;
use crate::moq_framer::{SubgroupHeader, write_datagram};
use crate::uni_stream_queue::StreamRank;
use crate::{
    AbsoluteLocation, DataStreamId, Error, Event, GroupOrder, MoQPublishError, MoQStatsEvent,
    ObjectHeader, ObjectStatus, PublishDone, RankInRequest, RequestId, ResetStreamErrorCode,
    TrackData, TrackItem, TrackProperties, TransportAction,
};

/// 10.4: of a track that does not say it.
const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;

/// More than any subgroup or object header has, without the properties.
const MAX_HEADER_BYTES: usize = 64;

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
            ..Self::default()
        }
    }

    /// The place of a subgroup among all of this subscription (5.1.2).
    pub(super) fn rank(
        &self,
        settings: &TrackSettings,
        group: u64,
        subgroup: Option<u64>,
        priority: Option<u8>,
    ) -> StreamRank {
        let order = settings.group_order.or(self.default_group_order);
        let publisher = priority.or(self.default_priority);
        let rank = RankInRequest {
            fill_in_other_order: false,
            group: match order {
                Some(GroupOrder::NewestFirst) => u64::MAX - group,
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
        // A PUBLISH needs no answer for that.
        if !request.accepted && matches!(request_id, RequestId::Peer(_)) {
            return Err(api_error("the SUBSCRIBE is not accepted yet"));
        }
        let is_new = matches!(
            item,
            TrackItem::BeginSubgroup { .. }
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
                self.end_of_subgroup(request_id, data_stream_id)
            }
            TrackItem::Reset {
                data_stream_id,
                code,
            } => {
                self.send_stream(request_id, data_stream_id)?;
                self.reset_data_stream(request_id, data_stream_id, code);
                self.update_room();
                self.send_publish_done(request_id);
                Ok(())
            }
            TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at,
            } => self.datagram(request_id, &header, &payload, last_in_group, at),
            TrackItem::PublishDone(done) => self.publish_done(request_id, done),
            TrackItem::BeginFill { .. } => Err(Error::NotSupported("fills are not built yet")),
            TrackItem::BeginFetch { .. }
            | TrackItem::EndOfFetch { .. }
            | TrackItem::EndOfNonExistentRange { .. }
            | TrackItem::EndOfUnknownRange { .. }
            | TrackItem::EndOfTimedOutRange { .. } => {
                Err(api_error("this item is only for a FETCH"))
            }
        }
    }

    pub(super) fn publisher(&mut self, request_id: RequestId) -> Option<&mut TrackPublisher> {
        match &mut self.requests.get_mut(&request_id)?.track {
            Track::Publisher(publisher) => Some(publisher),
            Track::Subscriber(_) => None,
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
        let version = self.version;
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
        let stream = StreamPublisher::new(writer, &header, buf.freeze(), timeouts, rank);
        self.unsent_bytes += stream.buffered();
        publisher.streams.insert(data_stream_id, stream);
        self.wait_for_credit(request_id, data_stream_id);
        self.open_waiting_streams();
        self.update_room();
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
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        check_object(request, header)?;
        let additional = MAX_HEADER_BYTES + header.extensions.len();
        self.check_room(request_id, data_stream_id, additional)?;

        let has_timeouts = has_timeouts_per_subgroup(self.version);
        let mut buf = BytesMut::new();
        let stream = self.send_stream(request_id, data_stream_id)?;
        stream.writer.write_object(&mut buf, header, length)?;
        stream.missing_payload = length;
        stream.is_last = header.status != ObjectStatus::Normal;
        let is_first = stream.object_at.replace(at).is_none();
        if is_first && stream.begins_with_first_object && has_timeouts {
            stream.timeouts.override_with(&header.extensions);
        }
        if stream.subgroup.is_none() {
            stream.subgroup = Some(header.id);
            self.update_rank(request_id, data_stream_id, false);
        }
        self.on_object_sent(request_id, header);
        self.push_unsent(request_id, data_stream_id, buf.freeze(), at);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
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
        self.check_room(request_id, data_stream_id, len)?;
        self.send_stream(request_id, data_stream_id)?
            .missing_payload = missing;
        self.push_unsent(request_id, data_stream_id, payload, at);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    fn end_of_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        let now = self.now;
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the last object is not complete"));
        }
        stream.fin = true;
        stream.complete_at.get_or_insert(now);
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
        stream.complete_at.get_or_insert(at);
        self.write_unsent(request_id, data_stream_id);
        Ok(())
    }

    /// One that still waits for credit is never opened, and does not count. The
    /// caller lets the others use the room (`update_room`).
    fn reset_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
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
        self.send_publish_done(request_id);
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
        let is_on_wire = request.stream_id.is_some();
        let timeouts = publisher.timeouts.effective(request.settings.timeouts());
        let deadline = timeouts.datagram_deadline(at);
        let is_late = deadline.is_some_and(|deadline| deadline <= self.now);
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
