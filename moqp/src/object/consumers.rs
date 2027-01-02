//! The objects of a track, in pieces, and the trait for whoever takes them.
//!
//! Track data looks the same in both directions. So a session, a receiver of whole objects, a
//! filter and the forwarder of a relay are all a [`TrackConsumer`], and can be put one behind the
//! other.

use std::time::Instant;

use bytes::Bytes;

use crate::code::ResetStreamErrorCode;
use crate::message::PublishDone;
use crate::object::{DataStreamId, ObjectHeader, SubgroupIdFormat};
use crate::setters::setters;
use crate::track::AbsoluteLocation;
use crate::{Error, RequestId};

/// What an item that waits counts at least, so that empty objects have a limit too.
pub(crate) const ITEM_BYTES: usize = 64;

/// One piece of a track.
///
/// Objects travel on data streams, and any number of them can be open at the same time. The items
/// of one stream come in this order:
///
/// 1. [`BeginSubgroup`](Self::BeginSubgroup), [`BeginFill`](Self::BeginFill) or
///    [`BeginFetch`](Self::BeginFetch).
/// 2. For each object, a [`BeginObject`](Self::BeginObject), and then its payload in any number of
///    [`ObjectPayload`](Self::ObjectPayload) items. In a fill or a FETCH, there can be ranges
///    without objects in between.
/// 3. [`EndOfSubgroup`](Self::EndOfSubgroup), [`EndOfFetch`](Self::EndOfFetch), or a
///    [`Reset`](Self::Reset), which can come at any time.
///
/// An object can also travel in a [`Datagram`](Self::Datagram), without a stream. A subscription
/// ends with [`PublishDone`](Self::PublishDone), after all of its streams.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackItem {
    /// Begins the stream of a subgroup.
    BeginSubgroup {
        /// The new stream.
        data_stream_id: DataStreamId,
        /// The Group ID of all objects on the stream.
        group: u64,
        /// The Subgroup ID of all objects on the stream.
        subgroup: SubgroupIdFormat,
        /// The Publisher Priority of the subgroup. `None` stands for that of the track.
        priority: Option<u8>,
        /// What else the header says.
        options: BeginSubgroupOptions,
    },
    /// Begins a fill: objects from before the subscription, which it has asked for with
    /// [`FillParameters`](crate::parameter::FillParameters).
    BeginFill {
        /// The new stream.
        data_stream_id: DataStreamId,
        /// The REQUEST_UPDATE that has asked for the fill. `None`: it was the SUBSCRIBE.
        update: Option<RequestId>,
    },
    /// Begins the response to a FETCH.
    BeginFetch {
        /// The new stream.
        data_stream_id: DataStreamId,
    },
    /// Begins an object. Its payload follows, unless it is empty.
    BeginObject {
        /// The stream.
        data_stream_id: DataStreamId,
        /// All about the object but its payload.
        header: ObjectHeader,
        /// The length of the payload in bytes.
        length: u64,
        /// When the object has arrived, or was made. Delivery timeouts count from here, so a relay
        /// passes it on unchanged.
        at: Instant,
    },
    /// The next part of the payload.
    ObjectPayload {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The bytes. All parts of an object together have the length that its beginning has
        /// announced.
        payload: Bytes,
    },
    /// In a fill or a FETCH: there are no objects from the last one up to a location.
    EndOfNonExistentRange {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The last location of the range, inclusive.
        end: AbsoluteLocation,
    },
    /// In a fill or a FETCH: it is not known whether there are objects from the last one up to a
    /// location.
    EndOfUnknownRange {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The last location of the range, inclusive.
        end: AbsoluteLocation,
    },
    /// In a fill or a FETCH: objects up to a location have not come in time. See
    /// [`FetchParameters::fill_timeout`](crate::parameter::FetchParameters::fill_timeout). Draft 22
    /// only.
    EndOfTimedOutRange {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The last location of the range, inclusive.
        end: AbsoluteLocation,
    },
    /// Ends the stream of a subgroup normally.
    EndOfSubgroup {
        /// The stream.
        data_stream_id: DataStreamId,
    },
    /// Ends the stream of a FETCH or a fill normally.
    EndOfFetch {
        /// The stream.
        data_stream_id: DataStreamId,
    },
    /// Ends any stream early, even in the middle of an object.
    Reset {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// A whole object without a stream. It may get lost on the way.
    Datagram {
        /// All about the object but its payload. It has no Subgroup ID.
        header: ObjectHeader,
        /// The payload.
        payload: Bytes,
        /// Whether this is the last object of its group.
        last_in_group: bool,
        /// When the object has arrived, or was made, as in [`BeginObject`](Self::BeginObject).
        at: Instant,
    },
    /// Ends the subscription. Nothing follows.
    ///
    /// Each accepted subscription ends with exactly one of them. If the publisher has not sent it,
    /// for example because the connection was lost, the session makes one up.
    PublishDone(PublishDone),
}

impl TrackItem {
    /// Returns the stream that the item belongs to, or `None` for a datagram and for the end of the
    /// subscription.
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

    /// Returns how many bytes the item counts while it waits somewhere.
    ///
    /// These are the extensions and the payload, and 64 bytes for the item itself, so that a
    /// buffer with a limit cannot fill up with empty items. The limits of this library count in
    /// the same way.
    ///
    /// # Examples
    ///
    /// ```
    /// use moqp::object::{DataStreamId, TrackItem};
    ///
    /// let item = TrackItem::ObjectPayload {
    ///     data_stream_id: DataStreamId::new(1),
    ///     payload: vec![0; 1000].into(),
    /// };
    /// assert_eq!(item.buffered_size(), 1064);
    /// ```
    pub fn buffered_size(&self) -> usize {
        // Without a wildcard: whoever adds a kind of item has to think about its size.
        let more = match self {
            Self::BeginObject { header, .. } => header.extensions.len(),
            Self::ObjectPayload { payload, .. } => payload.len(),
            Self::Datagram {
                header, payload, ..
            } => header.extensions.len() + payload.len(),
            Self::BeginSubgroup { .. }
            | Self::BeginFill { .. }
            | Self::BeginFetch { .. }
            | Self::EndOfNonExistentRange { .. }
            | Self::EndOfUnknownRange { .. }
            | Self::EndOfTimedOutRange { .. }
            | Self::EndOfSubgroup { .. }
            | Self::EndOfFetch { .. }
            | Self::Reset { .. }
            | Self::PublishDone(_) => 0,
        };
        ITEM_BYTES + more
    }

    pub(crate) fn is_end_of_stream(&self) -> bool {
        matches!(
            self,
            Self::EndOfSubgroup { .. } | Self::EndOfFetch { .. } | Self::Reset { .. }
        )
    }

    /// Adapts a [`BeginSubgroup`](Self::BeginSubgroup) for a stream that passes on only the objects
    /// from `object` on.
    ///
    /// `first_object` is the one with which the stream has begun originally. Items of other kinds
    /// stay as they are.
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

/// What the header of a subgroup says about its objects (section 11.3.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct BeginSubgroupOptions {
    /// Whether the last object of the group is on this stream.
    pub contains_last_in_group: bool,
    /// Whether the stream begins with the first object of the subgroup.
    pub begins_with_first_object: bool,
}

setters! {
    BeginSubgroupOptions {
        with_contains_last_in_group(contains_last_in_group: bool),
        with_begins_with_first_object(begins_with_first_object: bool),
    }
}

/// Whoever takes the objects of a track.
///
/// Only [`consume`](Self::consume) has to be implemented. The other methods build an item and pass
/// it on to `consume`, for whoever writes data.
///
/// A filter implements `consume` as well: it changes an item, or drops it, and calls the next
/// consumer. [`TrackConsumerFilter`](crate::filter::TrackConsumerFilter) and
/// [`ObjectFilter`](crate::filter::ObjectFilter) are ready to use.
///
/// # Errors
///
/// All methods return what the consumer says about the item. If it is
/// [`TooFarBehind`](crate::MoQPublishError::TooFarBehind), the item was not taken, and may come
/// again later.
///
/// # Examples
///
/// ```
/// use moqp::object::{TrackConsumer, TrackItem};
/// use moqp::{Error, RequestId};
///
/// /// Counts the bytes of all payloads.
/// #[derive(Default)]
/// struct Counter(usize);
///
/// impl TrackConsumer for Counter {
///     fn consume(&mut self, _: RequestId, item: TrackItem) -> Result<(), Error> {
///         if let TrackItem::ObjectPayload { payload, .. } = item {
///             self.0 += payload.len();
///         }
///         Ok(())
///     }
/// }
/// ```
pub trait TrackConsumer {
    /// Takes the next item of a request.
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error>;

    /// Begins the stream of a subgroup: [`TrackItem::BeginSubgroup`].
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

    /// Begins a fill: [`TrackItem::BeginFill`].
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

    /// Begins the response to a FETCH: [`TrackItem::BeginFetch`].
    fn begin_fetch(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::BeginFetch { data_stream_id })
    }

    /// Begins an object whose payload follows: [`TrackItem::BeginObject`].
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

    /// Adds to the payload of the object: [`TrackItem::ObjectPayload`].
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

    /// Passes on a whole object, as its beginning and its payload.
    ///
    /// If the beginning was taken and the payload was not, the error is that of the payload. The
    /// caller then has to repeat only [`object_payload`](Self::object_payload).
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

    /// Ends the stream of a subgroup: [`TrackItem::EndOfSubgroup`].
    fn end_of_subgroup(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::EndOfSubgroup { data_stream_id })
    }

    /// Ends the stream of a FETCH or a fill: [`TrackItem::EndOfFetch`].
    fn end_of_fetch(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Result<(), Error> {
        self.consume(request_id, TrackItem::EndOfFetch { data_stream_id })
    }

    /// Ends a stream early: [`TrackItem::Reset`].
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

    /// Passes on an object that travels as a datagram: [`TrackItem::Datagram`].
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

    /// Ends the subscription: [`TrackItem::PublishDone`].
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
