//! The data of a request that we serve: what the application writes.

use std::time::Instant;

use bytes::{Bytes, BytesMut};

use super::bidi_stream_control::{Track, TrackSettings};
use super::fill::RequestedFill;
use super::send_streams::{FetchStream, NewObject, Next, StreamName, StreamPublisher};
use super::{MoQSession, api_error};
use crate::code::ResetStreamErrorCode;
use crate::codec::{EndOfRange, MoQObjectStreamWriter};
use crate::filter::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::filter::{RangeFilters, SubscribeRange};
use crate::framer::{SubgroupHeader, write_datagram};
use crate::message::PublishDone;
use crate::object::DeliveryTimeouts;
use crate::object::{ObjectHeader, TrackItem};
use crate::parameter::{FillParameters, GroupOrder};
use crate::property::TrackProperties;
use crate::stats::MoQStatsEvent;
use crate::track::AbsoluteLocation;
use crate::transport::{RankInRequest, TransportAction};
use crate::uni_stream_queue::StreamRank;
use crate::{Error, RequestId, TrackData};

#[derive(Debug, Default)]
pub(super) struct TrackPublisher {
    track_alias: u64,
    /// The largest location that we know of.
    pub(super) largest: Option<AbsoluteLocation>,
    pub(super) default_priority: Option<u8>,
    default_group_order: Option<GroupOrder>,
    pub(super) timeouts: DeliveryTimeouts,
    /// Waits for the end of all streams. Nothing new starts.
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

impl MoQSession {
    pub(super) fn on_track_data(&mut self, data: TrackData) -> Result<(), Error> {
        let TrackData { request_id, item } = data;
        if let Some(data_stream_id) = item.data_stream_id()
            && self.send.is_cancelled((request_id, data_stream_id))
        {
            return Ok(()); // The application cannot know it yet.
        }
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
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
                self.begin_subgroup((request_id, data_stream_id), header)
            }
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                at,
            } => {
                let object = NewObject {
                    header: &header,
                    length,
                    at,
                };
                self.begin_object((request_id, data_stream_id), object)
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                let name = (request_id, data_stream_id);
                let (context, output) = (&self.context, &mut self.output);
                let ended = self.send.object_payload(context, output, name, payload)?;
                self.on_data_stream_sent(ended);
                Ok(())
            }
            TrackItem::EndOfSubgroup { data_stream_id } => {
                self.end_of_stream((request_id, data_stream_id), false)
            }
            TrackItem::EndOfFetch { data_stream_id } => {
                self.end_of_stream((request_id, data_stream_id), true)
            }
            TrackItem::Reset {
                data_stream_id,
                code,
            } => {
                let name = (request_id, data_stream_id);
                self.send
                    .reset(&self.context, &mut self.output, name, code)?;
                self.on_fetch_reset(request_id, code);
                self.on_data_stream_sent(Some(request_id));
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
                self.begin_fetch((request_id, data_stream_id))
            }
            TrackItem::EndOfNonExistentRange {
                data_stream_id,
                end,
            } => self.end_of_range((request_id, data_stream_id), EndOfRange::NonExistent, end),
            TrackItem::EndOfUnknownRange {
                data_stream_id,
                end,
            } => self.end_of_range((request_id, data_stream_id), EndOfRange::Unknown, end),
            TrackItem::EndOfTimedOutRange {
                data_stream_id,
                end,
            } => self.end_of_range((request_id, data_stream_id), EndOfRange::TimedOut, end),
        }
    }

    /// A new stream, with its header.
    fn add_stream(&mut self, name: StreamName, stream: StreamPublisher) {
        if let Some(rules) = self.requests.send_rules(name.0) {
            let (context, output) = (&self.context, &mut self.output);
            self.send.add_stream(context, output, name, rules, stream);
        }
        self.open_new_stream();
    }

    /// If there is credit for it.
    fn open_new_stream(&mut self) {
        self.open_waiting_streams();
        self.send.update_room(&self.context, &mut self.output);
    }

    fn begin_subgroup(&mut self, name: StreamName, header: SubgroupHeader) -> Result<(), Error> {
        let rules = self.requests.send_rules(name.0).ok_or(Error::UnknownId)?;
        if !rules.settings.forward {
            return Err(api_error("the subscription is paused"));
        }
        if self.send.contains(name) {
            return Err(Error::IdInUse);
        }
        let (context, output) = (&self.context, &mut self.output);
        self.send.check_room_for_stream(context)?;
        if rules.settings.range_filters.is_empty() {
            self.send.add_subgroup(context, output, name, rules, header);
            self.open_new_stream();
        } else {
            self.send
                .add_filtered_subgroup(context, output, name, rules, header);
        }
        Ok(())
    }

    fn begin_fetch(&mut self, name: StreamName) -> Result<(), Error> {
        let request = self.requests.get_mut(name.0).ok_or(Error::UnknownId)?;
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
        self.send.check_room_for_stream(&self.context)?;
        fetch.has_begun = true;
        let kind = FetchStream {
            is_fill: false,
            in_other_order: false,
            range: fetch.range,
            group_order: fetch.group_order,
            priority: None,
            reset: None,
        };
        self.add_fetch_stream(name, wire_id, kind, range_filters);
        Ok(())
    }

    /// For a FETCH or a fill. `wire_id`: what its FETCH_HEADER says.
    pub(super) fn add_fetch_stream(
        &mut self,
        name: StreamName,
        wire_id: u64,
        kind: FetchStream,
        range_filters: RangeFilters,
    ) {
        let version = self.context.version();
        let mut buf = BytesMut::new();
        let writer = MoQObjectStreamWriter::fetch(&mut buf, version, wire_id, kind.group_order);
        let stream = StreamPublisher::for_fetch(writer, buf.freeze(), kind, range_filters);
        self.add_stream(name, stream);
    }

    /// Objects up to `end` are missing.
    fn end_of_range(
        &mut self,
        name: StreamName,
        kind: EndOfRange,
        end: AbsoluteLocation,
    ) -> Result<(), Error> {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.end_of_range(context, output, name, kind, end)?;
        self.on_data_stream_sent(ended);
        Ok(())
    }

    fn begin_object(&mut self, name: StreamName, object: NewObject<'_>) -> Result<(), Error> {
        let is_subgroup = self.send.is_subgroup(name)?;
        let rules = self.requests.send_rules(name.0).ok_or(Error::UnknownId)?;
        let (context, output) = (&self.context, &mut self.output);
        let next = self
            .send
            .begin_object(context, output, name, rules, object)?;
        if is_subgroup {
            self.on_object_sent(name.0, object.header);
        }
        match next {
            Next::Nothing => return Ok(()),
            Next::Write => {}
            Next::OpenAndWrite => self.open_waiting_streams(),
        }
        self.write_unsent(name);
        Ok(())
    }

    fn on_object_sent(&mut self, request_id: RequestId, header: &ObjectHeader) {
        if let Some(publisher) = self.requests.publisher(request_id) {
            let location = AbsoluteLocation::new(header.group, header.id);
            publisher.largest = publisher.largest.max(Some(location));
        }
    }

    fn end_of_stream(&mut self, name: StreamName, of_fetch: bool) -> Result<(), Error> {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.end_of_stream(context, output, name, of_fetch)?;
        if let Some(publisher) = self.requests.publisher(name.0)
            && let Some(fetch) = &mut publisher.fetch
        {
            fetch.has_ended = true;
        }
        self.on_data_stream_sent(ended);
        Ok(())
    }

    pub(super) fn subgroup_complete(&mut self, name: StreamName, at: Instant) -> Result<(), Error> {
        if self.send.is_cancelled(name) {
            return Ok(()); // The application cannot know it yet.
        }
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.subgroup_complete(context, output, name, at)?;
        self.on_data_stream_sent(ended);
        Ok(())
    }

    /// The most important ones first, as far as there is credit. The control
    /// stream goes before all of them.
    pub(super) fn open_waiting_streams(&mut self) {
        while self.control.is_open()
            && let Some(name) = self.send.next_to_open(self.credit.uni())
        {
            // It may be too late already. Then it is never opened.
            self.check_data_stream_deadline(name);
            if self.send.contains(name)
                && let Some(stream_id) = self.credit.open_uni()
            {
                let (context, output) = (&self.context, &mut self.output);
                let ended = self.send.open(context, output, name, stream_id);
                self.on_data_stream_sent(ended);
            }
        }
    }

    pub(super) fn check_data_stream_deadline(&mut self, name: StreamName) {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.check_deadline(context, output, name);
        self.on_data_stream_sent(ended);
    }

    fn write_unsent(&mut self, name: StreamName) {
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.write_unsent(context, output, name);
        self.on_data_stream_sent(ended);
    }

    /// The subscriber has changed the request.
    pub(super) fn on_settings_changed(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let (context, output) = (&self.context, &mut self.output);
        let has_new_priority =
            self.send
                .update_settings(context, output, request_id, &request.settings);
        for data_stream_id in self.send.stream_ids(request_id) {
            let name = (request_id, data_stream_id);
            if let Some(rules) = self.requests.send_rules(request_id) {
                let (context, output) = (&self.context, &mut self.output);
                self.send
                    .update_rank(context, output, name, rules, has_new_priority);
            }
            // The timeouts may be shorter now.
            self.write_unsent(name);
        }
    }

    // --- The end

    /// One of its streams has ended, and the end of the request may have waited for it.
    pub(super) fn on_data_stream_sent(&mut self, request_id: Option<RequestId>) {
        if let Some(request_id) = request_id {
            self.send_publish_done(request_id);
            self.check_fetch_sent(request_id);
        }
    }

    /// If the request is a FETCH, its stream was the only one.
    fn on_fetch_reset(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        if let Some(publisher) = self.requests.publisher(request_id)
            && let Some(fetch) = &mut publisher.fetch
        {
            fetch.has_ended = true;
            fetch.reset = Some(code);
        }
    }

    /// The peer does not want this subgroup.
    pub(super) fn cancel_data_stream(&mut self, name: StreamName, code: ResetStreamErrorCode) {
        let (context, output) = (&self.context, &mut self.output);
        self.send.cancel_stream(context, output, name, code);
        self.on_fetch_reset(name.0, code);
        self.on_data_stream_sent(Some(name.0));
    }

    /// Each of them has its own end, before that of the request.
    pub(super) fn cancel_data_streams(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        if self.send.has_streams(request_id) {
            self.on_fetch_reset(request_id, code);
        }
        let (context, output) = (&self.context, &mut self.output);
        self.send.cancel_streams(context, output, request_id, code);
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
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        let rules = self.requests.send_rules(request_id);
        let rules = rules.ok_or(Error::UnknownId)?;
        rules.check_object(header)?;
        let publisher = rules.publisher;
        let filters = &request.settings.range_filters;
        if !filters.passes_object(header, publisher.default_priority) {
            self.on_object_sent(request_id, header);
            return Ok(());
        }
        let is_on_wire = request.stream.stream_id().is_some();
        let timeouts = publisher.timeouts.effective(request.settings.timeouts());
        let deadline = timeouts.datagram_deadline(at);
        let is_late = deadline.is_some_and(|deadline| deadline <= self.context.now());
        let mut buf = BytesMut::new();
        let alias = publisher.track_alias;
        write_datagram(&mut buf, alias, header, last_in_group, payload)?;
        self.on_object_sent(request_id, header);
        let fits = self.credit.fits_datagram(buf.len());
        if is_on_wire && fits && !is_late {
            self.act(TransportAction::SendDatagram(buf.freeze()));
        } else {
            self.stats(request_id, MoQStatsEvent::DatagramDropped);
        }
        Ok(())
    }
}
