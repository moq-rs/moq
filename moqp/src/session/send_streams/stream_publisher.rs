//! One data stream that we write.

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;

use crate::RequestId;
use crate::code::ResetStreamErrorCode;
use crate::codec::MoQObjectStreamWriter;
use crate::filter::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::filter::{RangeFilters, SubscribeRange};
use crate::framer::SubgroupHeader;
use crate::object::DeliveryTimeouts;
use crate::object::{DataStreamId, SubgroupIdFormat};
use crate::parameter::GroupOrder;
use crate::track::AbsoluteLocation;
use crate::transport::{RankInRequest, StreamId};
use crate::uni_stream_queue::{Lane, StreamRank};

/// What a stream with a FETCH_HEADER has more than a subgroup.
#[derive(Debug, Clone, Copy)]
pub(in crate::session) struct FetchStream {
    pub(in crate::session) is_fill: bool,
    /// Than the subscription that it fills.
    pub(in crate::session) in_other_order: bool,
    /// Its objects. `None`: what is published decides.
    pub(in crate::session) range: Option<SubscribeRange>,
    pub(in crate::session) group_order: GroupOrder,
    /// Of the subscriber. `None`: that of the request.
    pub(in crate::session) priority: Option<u8>,
    /// The fill has failed, but the subscriber has to see that there was one (3.4.1).
    pub(in crate::session) reset: Option<ResetStreamErrorCode>,
}

/// A stream that we write.
#[derive(Debug)]
pub(in crate::session) struct StreamPublisher {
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
    pub(super) unsent: VecDeque<Unsent>,
    pub(super) unsent_bytes: usize,
    /// Bytes that we handed to the transport,
    pub(super) handed: u64,
    /// and those that it has accepted.
    pub(super) written: u64,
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
    pub(super) flow: Flow,
    /// It counts in `SendRoom::busy`.
    pub(super) is_busy: bool,
}

#[derive(Debug)]
pub(super) struct Unsent {
    pub(super) data: Bytes,
    /// When its object arrived. `None`: the header of the stream.
    pub(super) at: Option<Instant>,
}

/// Whether the application may write. All but `Unblocked` are
/// `FlowControlState::Blocked` for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    /// In `SendStreams::waiting`, or its request is not on the wire.
    WaitsForCredit,
    /// It has enough to send.
    Blocked,
    /// All streams together have. It is in `SendRoom::waiting`.
    WaitsForRoom,
    Unblocked,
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
    pub(in crate::session) fn for_fetch(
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
    pub(super) fn own_priority(&self) -> Option<u8> {
        self.fetch.and_then(|fetch| fetch.priority)
    }

    pub(super) fn lane(&self, request_id: RequestId, data_stream_id: DataStreamId) -> Lane {
        (request_id, self.own_priority().map(|_| data_stream_id))
    }

    /// A fill that failed before it had credit. Only its header is left.
    pub(super) fn fail_later(&mut self, code: ResetStreamErrorCode) -> usize {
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

    pub(super) fn in_transport(&self) -> usize {
        usize::try_from(self.handed - self.written).unwrap_or(usize::MAX)
    }

    /// Accepted from the application, but not yet by the transport.
    pub(super) fn buffered(&self) -> usize {
        self.unsent_bytes + self.in_transport()
    }

    /// `None`: it can wait for ever.
    pub(super) fn deadline(&self, timeouts: DeliveryTimeouts) -> Option<Instant> {
        // The next object to go out is the oldest one.
        let next_object = self.unsent.iter().find_map(|unsent| unsent.at);
        let object = next_object.and_then(|at| timeouts.object_deadline(at));
        let subgroup = self
            .complete_at
            .and_then(|at| timeouts.subgroup_deadline(at));
        object.into_iter().chain(subgroup).min()
    }
}
