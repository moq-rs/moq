use std::time::Instant;

use bytes::Bytes;

use crate::{
    AbsoluteLocation, DataStreamId, Error, ObjectHeader, PublishDone, RequestId,
    ResetStreamErrorCode, SubgroupIdFormat,
};

/// Track data, the same in both directions.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackItem {
    BeginSubgroup {
        data_stream_id: DataStreamId,
        group: u64,
        subgroup: SubgroupIdFormat,
        /// `None`: the priority of the track.
        priority: Option<u8>,
        options: BeginSubgroupOptions,
    },
    /// `update` names the REQUEST_UPDATE that asked, if SUBSCRIBE did not.
    BeginFill {
        data_stream_id: DataStreamId,
        update: Option<RequestId>,
    },
    BeginFetch {
        data_stream_id: DataStreamId,
    },
    /// Starts an object. `length` payload bytes follow in `ObjectPayload` items.
    /// `at`: when it arrived from upstream or was produced. Delivery timeouts
    /// count from here, so a relay passes it on unchanged.
    BeginObject {
        data_stream_id: DataStreamId,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    },
    ObjectPayload {
        data_stream_id: DataStreamId,
        payload: Bytes,
    },
    /// FETCH and fill streams only, as are the next two. `end` is inclusive.
    EndOfNonExistentRange {
        data_stream_id: DataStreamId,
        end: AbsoluteLocation,
    },
    EndOfUnknownRange {
        data_stream_id: DataStreamId,
        end: AbsoluteLocation,
    },
    /// Draft 22 only.
    EndOfTimedOutRange {
        data_stream_id: DataStreamId,
        end: AbsoluteLocation,
    },
    /// Terminal for the stream: FIN.
    EndOfSubgroup {
        data_stream_id: DataStreamId,
    },
    /// The same, for FETCH and fill streams.
    EndOfFetch {
        data_stream_id: DataStreamId,
    },
    /// Terminal for the stream: RESET_STREAM.
    Reset {
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    },
    Datagram {
        header: ObjectHeader,
        payload: Bytes,
        last_in_group: bool,
        at: Instant,
    },
    /// Terminal for the request: PUBLISH_DONE. The subscriber also gets one, made
    /// up by the session, if an accepted subscription ends in any other way.
    PublishDone(PublishDone),
}

impl TrackItem {
    /// `None`: it is about the request itself, or a datagram.
    pub fn data_stream_id(&self) -> Option<DataStreamId> {
        match self {
            Self::BeginSubgroup { data_stream_id, .. }
            | Self::BeginFill { data_stream_id, .. }
            | Self::BeginFetch { data_stream_id }
            | Self::BeginObject { data_stream_id, .. }
            | Self::ObjectPayload { data_stream_id, .. }
            | Self::EndOfNonExistentRange { data_stream_id, .. }
            | Self::EndOfUnknownRange { data_stream_id, .. }
            | Self::EndOfTimedOutRange { data_stream_id, .. }
            | Self::EndOfSubgroup { data_stream_id }
            | Self::EndOfFetch { data_stream_id }
            | Self::Reset { data_stream_id, .. } => Some(*data_stream_id),
            Self::Datagram { .. } | Self::PublishDone(_) => None,
        }
    }

    pub(crate) fn is_end_of_stream(&self) -> bool {
        matches!(
            self,
            Self::EndOfSubgroup { .. } | Self::EndOfFetch { .. } | Self::Reset { .. }
        )
    }

    /// For a `BeginSubgroup`: how the stream begins if we pass it on only from this object.
    /// `first_object`: the one that the stream began with when we got it. Other items do not
    /// change.
    #[must_use]
    pub fn from_object(mut self, first_object: u64, object: u64) -> Self {
        if let Self::BeginSubgroup {
            subgroup, options, ..
        } = &mut self
            && object != first_object
        {
            options.begins_with_first_object = false;
            // The receiver would take the ID from the object that it gets first.
            if *subgroup == SubgroupIdFormat::FirstObject {
                *subgroup = SubgroupIdFormat::Present(first_object);
            }
        }
        self
    }
}

/// 11.3.1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct BeginSubgroupOptions {
    /// The stream carries the group's last object.
    pub contains_last_in_group: bool,
    /// The stream starts at the subgroup's first object.
    pub begins_with_first_object: bool,
}

/// Whoever takes track data. A filter implements `consume`, changes the item
/// and calls the next consumer. The other methods only build items.
///
/// `TrackConsumerFilter` and `ObjectFilter` are ready-made ones.
pub trait TrackConsumer {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error>;

    fn begin_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        group: u64,
        subgroup: SubgroupIdFormat,
        priority: Option<u8>,
        options: BeginSubgroupOptions,
    ) -> Result<(), Error> {
        let item = TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            subgroup,
            priority,
            options,
        };
        self.consume(request_id, item)
    }

    fn begin_fill(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        update: Option<RequestId>,
    ) -> Result<(), Error> {
        let item = TrackItem::BeginFill {
            data_stream_id,
            update,
        };
        self.consume(request_id, item)
    }

    fn begin_fetch(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::BeginFetch { data_stream_id })
    }

    fn begin_object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        let item = TrackItem::BeginObject {
            data_stream_id,
            header,
            length,
            at,
        };
        self.consume(request_id, item)
    }

    fn object_payload(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        payload: Bytes,
    ) -> Result<(), Error> {
        let item = TrackItem::ObjectPayload {
            data_stream_id,
            payload,
        };
        self.consume(request_id, item)
    }

    /// A complete object.
    fn object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: ObjectHeader,
        payload: Bytes,
        at: Instant,
    ) -> Result<(), Error> {
        self.begin_object(request_id, data_stream_id, header, payload.len() as u64, at)?;
        if payload.is_empty() {
            Ok(())
        } else {
            self.object_payload(request_id, data_stream_id, payload)
        }
    }

    fn end_of_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::EndOfSubgroup { data_stream_id })
    }

    fn end_of_fetch(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::EndOfFetch { data_stream_id })
    }

    fn reset(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    ) -> Result<(), Error> {
        let item = TrackItem::Reset {
            data_stream_id,
            code,
        };
        self.consume(request_id, item)
    }

    fn datagram(
        &mut self,
        request_id: RequestId,
        header: ObjectHeader,
        payload: Bytes,
        last_in_group: bool,
        at: Instant,
    ) -> Result<(), Error> {
        let item = TrackItem::Datagram {
            header,
            payload,
            last_in_group,
            at,
        };
        self.consume(request_id, item)
    }

    fn publish_done(&mut self, request_id: RequestId, done: PublishDone) -> Result<(), Error> {
        self.consume(request_id, TrackItem::PublishDone(done))
    }
}

impl<C: TrackConsumer + ?Sized> TrackConsumer for &mut C {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        (**self).consume(request_id, item)
    }
}

impl<C: TrackConsumer + ?Sized> TrackConsumer for Box<C> {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        (**self).consume(request_id, item)
    }
}
