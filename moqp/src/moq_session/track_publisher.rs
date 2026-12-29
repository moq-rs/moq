//! The data of a subscription that we serve: subgroup streams and datagrams.

use std::collections::BTreeMap;

use bytes::{Bytes, BytesMut};

use super::bidi_stream_control::{Request, Track, TrackSettings};
use super::{MoQSession, api_error};
use crate::moq_codec::MoQObjectStreamWriter;
use crate::moq_framer::{SubgroupHeader, write_datagram};
use crate::{
    AbsoluteLocation, DataStreamId, Error, Event, FlowControlState, GroupOrder, MoQPublishError,
    MoQStatsEvent, ObjectHeader, ObjectStatus, PublishDone, RankInRequest, RequestId,
    ResetStreamErrorCode, SendPriority, StreamId, SubgroupIdFormat, TrackData, TrackItem,
    TrackProperties, TransportAction,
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
    /// That we have opened.
    pub(super) stream_count: u64,
    /// That have not ended yet.
    pub(super) streams: BTreeMap<DataStreamId, SendStream>,
    /// Waits for the end of `streams`. Nothing new starts.
    pub(super) publish_done: Option<PublishDone>,
}

/// A subgroup stream that we write.
#[derive(Debug)]
pub(super) struct SendStream {
    /// `None`: it waits for credit, with `unsent`.
    stream_id: Option<StreamId>,
    priority: SendPriority,
    writer: MoQObjectStreamWriter,
    unsent: Vec<Bytes>,
    unsent_bytes: usize,
    /// Of the object that was begun.
    missing_payload: u64,
    /// The object that ends the group or the track is through.
    is_last: bool,
    /// The application has ended it.
    fin: bool,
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
            ..Self::default()
        }
    }

    /// 5.1.
    fn priority(
        &self,
        request_id: RequestId,
        settings: &TrackSettings,
        header: &SubgroupHeader,
    ) -> SendPriority {
        let order = settings.group_order.or(self.default_group_order);
        let publisher = header.priority.or(self.default_priority);
        SendPriority::Data {
            subscriber: settings.priority,
            publisher: publisher.unwrap_or(DEFAULT_PUBLISHER_PRIORITY),
            request: request_id,
            rank: RankInRequest {
                fill_in_other_order: false,
                group: match order {
                    Some(GroupOrder::NewestFirst) => u64::MAX - header.group,
                    _ => header.group,
                },
                from_subscription: true,
                subgroup: match header.subgroup {
                    SubgroupIdFormat::Present(id) => id,
                    SubgroupIdFormat::Zero | SubgroupIdFormat::FirstObject => 0,
                },
            },
        }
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
                at: _, // Delivery timeouts are not built yet.
            } => self.begin_object(request_id, data_stream_id, &header, length),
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
                self.send_publish_done(request_id);
                Ok(())
            }
            TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at: _,
            } => self.datagram(request_id, &header, &payload, last_in_group),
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

    fn publisher(&mut self, request_id: RequestId) -> Option<&mut TrackPublisher> {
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
    ) -> Result<&mut SendStream, Error> {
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
        self.check_unsent(0, MAX_HEADER_BYTES)?;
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
        let priority = publisher.priority(request_id, &request.settings, &header);
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::subgroup(&mut buf, version, header);
        let unsent = buf.freeze();
        let unsent_bytes = unsent.len();
        let stream = SendStream {
            stream_id: None,
            priority,
            writer,
            unsent: vec![unsent],
            unsent_bytes,
            missing_payload: 0,
            is_last: false,
            fin: false,
        };
        publisher.streams.insert(data_stream_id, stream);
        self.unsent_bytes += unsent_bytes;
        self.waiting_streams.push_back((request_id, data_stream_id));
        self.open_waiting_streams();
        Ok(())
    }

    /// First come, first served, but never before the request itself.
    pub(super) fn open_waiting_streams(&mut self) {
        let mut index = 0;
        while self.control_stream.is_some()
            && self.uni_credit > 0
            && let Some(&(request_id, data_stream_id)) = self.waiting_streams.get(index)
        {
            let is_on_wire = |request: &Request| request.stream_id.is_some();
            if !self.requests.get(&request_id).is_some_and(is_on_wire) {
                index += 1;
                continue;
            }
            self.waiting_streams.remove(index);
            self.open_data_stream(request_id, data_stream_id);
        }
    }

    fn open_data_stream(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let stream_id = StreamId::Local(self.next_stream_id);
        let Some(publisher) = self.publisher(request_id) else {
            return;
        };
        let Some(stream) = publisher.streams.get_mut(&data_stream_id) else {
            return;
        };
        stream.stream_id = Some(stream_id);
        let (priority, fin) = (stream.priority, stream.fin);
        let unsent = std::mem::take(&mut stream.unsent);
        let unsent_bytes = std::mem::take(&mut stream.unsent_bytes);
        publisher.stream_count += 1;
        self.unsent_bytes -= unsent_bytes;
        self.next_stream_id += 1;
        self.uni_credit -= 1;
        self.data_streams
            .insert(stream_id, (request_id, data_stream_id));
        self.act(TransportAction::CreateUniStream {
            stream_id,
            priority,
        });
        for data in unsent {
            self.write_data(stream_id, data, false);
        }
        self.stats(
            request_id,
            MoQStatsEvent::SubscriptionStreamOpened { data_stream_id },
        );
        if fin {
            self.finish_data_stream(request_id, data_stream_id, stream_id);
        } else {
            self.emit(Event::FlowControl {
                request_id,
                data_stream_id,
                state: FlowControlState::Unblocked,
            });
        }
    }

    fn write_data(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        self.act(TransportAction::WriteStreamData {
            stream_id,
            data,
            fin,
        });
    }

    /// `on_stream`: already waiting on this stream. `additional`: bytes that
    /// would join them.
    fn check_unsent(&self, on_stream: usize, additional: usize) -> Result<(), Error> {
        let limits = self.settings.buffering_thresholds;
        if on_stream.saturating_add(additional) > limits.per_stream_send
            || self.unsent_bytes.saturating_add(additional) > limits.per_session_send
        {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        Ok(())
    }

    /// Writes to the stream, or keeps it until the stream is open.
    fn write_or_keep(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        data: Bytes,
    ) -> Result<(), Error> {
        let len = data.len();
        let stream = self.send_stream(request_id, data_stream_id)?;
        if let Some(stream_id) = stream.stream_id {
            self.write_data(stream_id, data, false);
        } else {
            stream.unsent.push(data);
            stream.unsent_bytes += len;
            self.unsent_bytes += len;
        }
        Ok(())
    }

    fn begin_object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: &ObjectHeader,
        length: u64,
    ) -> Result<(), Error> {
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        if stream.is_last {
            let reason = "an object after the end of the group";
            return Err(MoQPublishError::MalformedTrack(reason).into());
        }
        if stream.stream_id.is_none() {
            let on_stream = stream.unsent_bytes;
            let additional = MAX_HEADER_BYTES + header.extensions.len();
            self.check_unsent(on_stream, additional)?;
        }
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        check_object(request, header)?;

        let mut buf = BytesMut::new();
        let stream = self.send_stream(request_id, data_stream_id)?;
        stream.writer.write_object(&mut buf, header, length)?;
        stream.missing_payload = length;
        stream.is_last = header.status != ObjectStatus::Normal;
        self.write_or_keep(request_id, data_stream_id, buf.freeze())?;
        self.on_object_sent(request_id, header);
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
        let Some(missing) = stream.missing_payload.checked_sub(len as u64) else {
            return Err(api_error("more payload than the object has"));
        };
        if stream.stream_id.is_none() {
            let on_stream = stream.unsent_bytes;
            self.check_unsent(on_stream, len)?;
        }
        self.send_stream(request_id, data_stream_id)?
            .missing_payload = missing;
        self.write_or_keep(request_id, data_stream_id, payload)
    }

    fn end_of_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        let stream = self.send_stream(request_id, data_stream_id)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the last object is not complete"));
        }
        stream.fin = true;
        if let Some(stream_id) = stream.stream_id {
            self.finish_data_stream(request_id, data_stream_id, stream_id);
        }
        Ok(())
    }

    fn finish_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        stream_id: StreamId,
    ) {
        self.write_data(stream_id, Bytes::new(), true);
        self.egress.on_write(stream_id);
        self.data_streams.remove(&stream_id);
        if let Some(publisher) = self.publisher(request_id) {
            publisher.streams.remove(&data_stream_id);
        }
        self.stats(
            request_id,
            MoQStatsEvent::SubscriptionStreamClosed { data_stream_id },
        );
        self.send_publish_done(request_id);
    }

    /// One that still waits for credit is never opened, and does not count.
    fn reset_data_stream(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
        let Some(publisher) = self.publisher(request_id) else {
            return;
        };
        let Some(stream) = publisher.streams.remove(&data_stream_id) else {
            return;
        };
        self.unsent_bytes -= stream.unsent_bytes;
        match stream.stream_id {
            Some(stream_id) => {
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
            None => {
                let waiting = (request_id, data_stream_id);
                self.waiting_streams.retain(|stream| *stream != waiting);
            }
        }
    }

    // --- The end, not by the application

    /// The peer does not want this subgroup.
    pub(super) fn on_data_stop_sending(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) {
        self.cancel_data_stream(request_id, data_stream_id, code);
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
    }

    /// The same, but the application knows.
    pub(super) fn drop_data_streams(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        for data_stream_id in self.data_stream_ids(request_id) {
            self.reset_data_stream(request_id, data_stream_id, code);
        }
    }

    fn data_stream_ids(&mut self, request_id: RequestId) -> Vec<DataStreamId> {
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
    ) -> Result<(), Error> {
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        check_object(request, header)?;
        let Track::Publisher(publisher) = &request.track else {
            return Err(Error::UnknownId);
        };
        let is_on_wire = request.stream_id.is_some();
        let mut buf = BytesMut::new();
        let alias = publisher.track_alias;
        write_datagram(&mut buf, alias, header, last_in_group, payload)?;
        self.on_object_sent(request_id, header);
        let fits = self.max_datagram_size.is_some_and(|size| buf.len() <= size);
        if is_on_wire && fits {
            self.act(TransportAction::SendDatagram(buf.freeze()));
        } else {
            self.stats(request_id, MoQStatsEvent::DatagramDropped);
        }
        Ok(())
    }
}
