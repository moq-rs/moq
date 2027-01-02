//! Whole objects, from the pieces in which a track comes.

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use bytes::Bytes;

use crate::object::consumers::ITEM_BYTES;
use crate::object::{DataStreamId, ObjectHeader, TrackConsumer, TrackItem};
use crate::{Error, MoQPublishError, RequestId};

/// How an object has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectOrigin {
    /// On a stream of the subscription, or in a datagram.
    Live,
    /// In a fill: it was published before the subscription.
    Fill,
    /// In the response to a FETCH.
    Fetch,
}

/// A whole object.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceivedObject {
    /// How it has come.
    pub origin: ObjectOrigin,
    /// The stream that it was on, or `None` for a datagram.
    pub data_stream_id: Option<DataStreamId>,
    /// All about the object but its payload.
    ///
    /// Look at [`ObjectHeader::status`]: the end of a group or of the track is also an object,
    /// without a payload.
    pub header: ObjectHeader,
    /// The payload.
    pub payload: Bytes,
    /// When the object has begun to arrive. Whoever passes it on leaves this as it is.
    pub at: Instant,
}

/// What an [`ObjectReceiver`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReceivedItem {
    /// A whole object.
    Object(ReceivedObject),
    /// An object for which there was no room, so it was left out. See [`ObjectReceiver::new`].
    TooLarge {
        /// How it has come.
        origin: ObjectOrigin,
        /// All about the object but its payload.
        header: ObjectHeader,
        /// The length of the payload in bytes.
        length: u64,
    },
    /// What is no part of an object, as it came: where a stream begins and ends, the ranges that a
    /// FETCH reports as missing, and PUBLISH_DONE.
    Other(TrackItem),
}

#[derive(Debug)]
struct Stream {
    origin: ObjectOrigin,
    object: Option<Unfinished>,
}

#[derive(Debug)]
struct Unfinished {
    header: ObjectHeader,
    length: u64,
    at: Instant,
    payload: Payload,
    received: u64,
    /// There is no room, so the rest is thrown away.
    is_skipped: bool,
}

/// What has come of a payload.
#[derive(Debug)]
enum Payload {
    /// One piece, or nothing. It is not copied.
    One(Bytes),
    /// Several. They may be tiny, so each of them kept alone could take much more than its bytes.
    Joined(Vec<u8>),
}

impl Payload {
    fn len(&self) -> usize {
        match self {
            Self::One(piece) => piece.len(),
            Self::Joined(joined) => joined.len(),
        }
    }

    /// The peer has only promised the whole `length`. So there is never room for more than twice of
    /// what has come, and in the end there is exactly enough.
    fn push(&mut self, piece: Bytes, length: usize) {
        let len = self.len() + piece.len();
        if let Self::One(first) = self {
            if first.is_empty() {
                *first = piece;
                return;
            }
            let mut joined = Vec::with_capacity(length.min(2 * len));
            joined.extend_from_slice(first);
            *self = Self::Joined(joined);
        }
        if let Self::Joined(joined) = self {
            if joined.capacity() < len {
                joined.reserve_exact(length.min(2 * len) - joined.len());
            }
            joined.extend_from_slice(&piece);
        }
    }
}

impl From<Payload> for Bytes {
    fn from(payload: Payload) -> Self {
        match payload {
            Payload::One(piece) => piece,
            Payload::Joined(joined) => joined.into(),
        }
    }
}

/// Puts the objects of one subscription or one FETCH together.
///
/// It is the end of a chain of consumers: [`consume`](TrackConsumer::consume) takes the pieces, and
/// [`poll_read`](Self::poll_read) returns the objects. The request is always the same, so the ID
/// that `consume` gets does not matter.
///
/// The objects of a stream stay in order. Those of a fill come from the same receiver, and
/// [`ReceivedObject::origin`] tells them apart. If a stream is reset in the middle of an object,
/// that object is dropped.
///
/// The last item is a [`ReceivedItem::Other`]: PUBLISH_DONE for a subscription, and the end of the
/// stream for a FETCH.
///
/// # Errors
///
/// `consume` returns [`TooFarBehind`](MoQPublishError::TooFarBehind) if too much waits to be read.
/// The item was not taken then: call `poll_read`, and try again.
///
/// # Examples
///
/// ```
/// use std::time::Instant;
///
/// use moqp::object::{DataStreamId, ObjectHeader, ObjectReceiver, ReceivedItem, TrackConsumer};
/// use moqp::{Error, RequestId};
///
/// fn main() -> Result<(), Error> {
///     let (request, stream) = (RequestId::Local(0), DataStreamId::new(0));
///     let mut receiver = ObjectReceiver::default();
///     receiver.begin_fetch(request, stream)?;
///     receiver.begin_object(request, stream, ObjectHeader::new(4, 0), 10, Instant::now())?;
///     receiver.object_payload(request, stream, "in two".into())?;
///     receiver.object_payload(request, stream, " pcs".into())?;
///
///     assert!(matches!(receiver.poll_read(), Some(ReceivedItem::Other(_))));
///     let Some(ReceivedItem::Object(object)) = receiver.poll_read() else {
///         panic!("the object is complete");
///     };
///     assert_eq!(object.payload, "in two pcs");
///     Ok(())
/// }
/// ```
#[derive(Debug)]
pub struct ObjectReceiver {
    streams: BTreeMap<DataStreamId, Stream>,
    ready: VecDeque<ReceivedItem>,
    /// Of `ready`, and of the pieces in `streams`.
    ready_bytes: usize,
    unfinished_bytes: usize,
    max_bytes: usize,
}

impl Default for ObjectReceiver {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_BYTES)
    }
}

fn bytes_of(item: &ReceivedItem) -> usize {
    ITEM_BYTES
        + match item {
            ReceivedItem::Object(object) => object.payload.len() + object.header.extensions.len(),
            ReceivedItem::TooLarge { header, .. } => header.extensions.len(),
            ReceivedItem::Other(_) => 0,
        }
}

impl ObjectReceiver {
    /// The limit of [`ObjectReceiver::default`]: 64 MiB.
    pub const DEFAULT_MAX_BYTES: usize = 64 << 20;

    /// Creates a receiver for objects with at most `max_bytes` of payload, in streams and in
    /// datagrams.
    ///
    /// A larger one is left out, and reported as [`ReceivedItem::TooLarge`]. So is one that finds no
    /// room, because too many others are incomplete at the same time. With a limit of zero, only
    /// objects without a payload arrive.
    ///
    /// The same limit counts twice: once for the objects that are ready to be read, and once for the
    /// pieces of those that are not complete. So up to twice as much can wait, and the last item
    /// that was taken.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            streams: BTreeMap::new(),
            ready: VecDeque::new(),
            ready_bytes: 0,
            unfinished_bytes: 0,
            max_bytes,
        }
    }

    /// Returns the next object, or what else has happened.
    pub fn poll_read(&mut self) -> Option<ReceivedItem> {
        let item = self.ready.pop_front()?;
        self.ready_bytes -= bytes_of(&item);
        Some(item)
    }

    fn push(&mut self, item: ReceivedItem) {
        self.ready_bytes += bytes_of(&item);
        self.ready.push_back(item);
    }

    fn begin(&mut self, data_stream_id: DataStreamId, origin: ObjectOrigin, item: TrackItem) {
        self.end(data_stream_id);
        let stream = Stream {
            origin,
            object: None,
        };
        self.streams.insert(data_stream_id, stream);
        self.push(ReceivedItem::Other(item));
    }

    fn end(&mut self, data_stream_id: DataStreamId) {
        if let Some(object) = self.streams.remove(&data_stream_id).and_then(|s| s.object) {
            self.unfinished_bytes -= object.payload.len();
        }
    }

    fn begin_object(
        &mut self,
        data_stream_id: DataStreamId,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        let max_bytes = self.max_bytes;
        let stream = self.stream(data_stream_id)?;
        if stream.object.is_some() {
            return Err(out_of_order("the object before is not complete"));
        }
        stream.object = Some(Unfinished {
            is_skipped: usize::try_from(length).map_or(true, |length| length > max_bytes),
            header,
            length,
            at,
            payload: Payload::One(Bytes::new()),
            received: 0,
        });
        self.finish_object(data_stream_id);
        Ok(())
    }

    fn object_payload(&mut self, id: DataStreamId, payload: Bytes) -> Result<(), Error> {
        let room = self.max_bytes.saturating_sub(self.unfinished_bytes);
        let object = self.stream(id)?.object.as_mut();
        let object = object.ok_or(out_of_order("no object has begun"))?;
        let received = object.received + payload.len() as u64;
        if received > object.length {
            return Err(out_of_order("the payload is longer than its object"));
        }
        object.received = received;
        let (mut added, mut removed) = (0, 0);
        if !object.is_skipped && payload.len() <= room {
            added = payload.len();
            // It is at most `max_bytes`, or the object would be skipped.
            let length = usize::try_from(object.length).unwrap_or(usize::MAX);
            object.payload.push(payload, length);
        } else if !object.is_skipped {
            object.is_skipped = true;
            removed = object.payload.len();
            object.payload = Payload::One(Bytes::new());
        }
        self.unfinished_bytes = self.unfinished_bytes + added - removed;
        self.finish_object(id);
        Ok(())
    }

    fn stream(&mut self, id: DataStreamId) -> Result<&mut Stream, Error> {
        self.streams.get_mut(&id).ok_or(Error::UnknownId)
    }

    /// If all of it is there.
    fn finish_object(&mut self, data_stream_id: DataStreamId) {
        let Some(stream) = self.streams.get_mut(&data_stream_id) else {
            return;
        };
        let origin = stream.origin;
        let is_complete = |object: &mut Unfinished| object.received == object.length;
        let Some(object) = stream.object.take_if(is_complete) else {
            return;
        };
        self.unfinished_bytes -= object.payload.len();
        self.push(if object.is_skipped {
            ReceivedItem::TooLarge {
                origin,
                header: object.header,
                length: object.length,
            }
        } else {
            ReceivedItem::Object(ReceivedObject {
                origin,
                data_stream_id: Some(data_stream_id),
                header: object.header,
                payload: object.payload.into(),
                at: object.at,
            })
        });
    }
}

fn out_of_order(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// The request is always the same, so its ID does not matter. `TooFarBehind`: `poll_read` has to
/// take something first. The item was not taken.
impl TrackConsumer for ObjectReceiver {
    fn consume(&mut self, _: RequestId, item: TrackItem) -> Result<(), Error> {
        // Something has to be there to read, or the caller would wait for ever.
        if !self.ready.is_empty() && self.ready_bytes >= self.max_bytes {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        match item {
            TrackItem::BeginSubgroup { data_stream_id, .. } => {
                self.begin(data_stream_id, ObjectOrigin::Live, item);
            }
            TrackItem::BeginFill { data_stream_id, .. } => {
                self.begin(data_stream_id, ObjectOrigin::Fill, item);
            }
            TrackItem::BeginFetch { data_stream_id } => {
                self.begin(data_stream_id, ObjectOrigin::Fetch, item);
            }
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                at,
            } => return self.begin_object(data_stream_id, header, length, at),
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => return self.object_payload(data_stream_id, payload),
            TrackItem::Datagram {
                header,
                payload,
                at,
                ..
            } => {
                let origin = ObjectOrigin::Live;
                self.push(if payload.len() > self.max_bytes {
                    ReceivedItem::TooLarge {
                        origin,
                        header,
                        length: payload.len() as u64,
                    }
                } else {
                    ReceivedItem::Object(ReceivedObject {
                        origin,
                        data_stream_id: None,
                        header,
                        payload,
                        at,
                    })
                });
            }
            TrackItem::EndOfSubgroup { data_stream_id }
            | TrackItem::EndOfFetch { data_stream_id }
            | TrackItem::Reset { data_stream_id, .. } => {
                self.end(data_stream_id);
                self.push(ReceivedItem::Other(item));
            }
            TrackItem::EndOfNonExistentRange { .. }
            | TrackItem::EndOfUnknownRange { .. }
            | TrackItem::EndOfTimedOutRange { .. }
            | TrackItem::PublishDone(_) => self.push(ReceivedItem::Other(item)),
        }
        Ok(())
    }
}
