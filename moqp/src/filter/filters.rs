//! Ready-made filters for track data.
//!
//! Each stands before another [`TrackConsumer`]: a session, an
//! [`ObjectReceiver`](crate::object::ObjectReceiver), a forwarder, or one more filter. For
//! requests, a filter is a [`Publisher`](crate::request::Publisher) or a
//! [`Subscriber`](crate::request::Subscriber) that has a `downstream`.

use std::collections::BTreeMap;

use crate::object::{DataStreamId, ObjectHeader, TrackConsumer, TrackItem};
use crate::{Error, RequestId};

/// A filter that shows every item to a function.
///
/// The function returns the item, or another one in its place, or `None` to drop it. It sees single
/// items: to drop whole objects, use [`ObjectFilter`], which knows what belongs to them.
///
/// # Examples
///
/// ```
/// use moqp::filter::TrackConsumerFilter;
/// use moqp::object::{ObjectReceiver, TrackItem};
///
/// // Takes the priorities off all subgroups, so that the one of the track counts.
/// let filter = TrackConsumerFilter::new(ObjectReceiver::default(), |_, mut item| {
///     if let TrackItem::BeginSubgroup { priority, .. } = &mut item {
///         *priority = None;
///     }
///     Some(item)
/// });
/// ```
#[derive(Debug)]
pub struct TrackConsumerFilter<C, F> {
    downstream: C,
    filter: F,
}

impl<C, F> TrackConsumerFilter<C, F>
where
    C: TrackConsumer,
    F: FnMut(RequestId, TrackItem) -> Option<TrackItem>,
{
    /// Puts a function before a consumer.
    pub fn new(downstream: C, filter: F) -> Self {
        Self { downstream, filter }
    }

    /// Returns the consumer behind the filter.
    pub fn downstream(&mut self) -> &mut C {
        &mut self.downstream
    }

    /// Takes the filter apart, and returns the consumer behind it.
    pub fn into_downstream(self) -> C {
        self.downstream
    }
}

impl<C, F> TrackConsumer for TrackConsumerFilter<C, F>
where
    C: TrackConsumer,
    F: FnMut(RequestId, TrackItem) -> Option<TrackItem>,
{
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        match (self.filter)(request_id, item) {
            Some(item) => self.downstream.consume(request_id, item),
            None => Ok(()),
        }
    }
}

/// A filter that lets only some objects of a subscription pass.
///
/// A stream begins downstream with the first object that passes, or not at all. A FETCH and a fill
/// pass as they are, because an object that is missing there would mean that it does not exist.
///
/// For what a subscriber can ask for itself, see [`RangeFilters`](crate::filter::RangeFilters).
///
/// # Examples
///
/// ```
/// use moqp::filter::ObjectFilter;
/// use moqp::object::ObjectReceiver;
///
/// // Only the first object of each group.
/// let filter = ObjectFilter::new(ObjectReceiver::default(), |header| header.id == 0);
/// ```
#[derive(Debug)]
pub struct ObjectFilter<C, F> {
    downstream: C,
    passes: F,
    /// Of subgroups only.
    streams: BTreeMap<(RequestId, DataStreamId), FilteredStream>,
}

#[derive(Debug)]
struct FilteredStream {
    /// Until an object passes.
    begin: Option<TrackItem>,
    first_object: Option<u64>,
    /// The payload that comes belongs to an object that does not pass.
    drops_payload: bool,
}

impl<C, F> ObjectFilter<C, F>
where
    C: TrackConsumer,
    F: FnMut(&ObjectHeader) -> bool,
{
    /// Puts a filter before a consumer. `passes` says which objects go through.
    pub fn new(downstream: C, passes: F) -> Self {
        Self {
            downstream,
            passes,
            streams: BTreeMap::new(),
        }
    }

    /// Returns the consumer behind the filter.
    pub fn downstream(&mut self) -> &mut C {
        &mut self.downstream
    }

    /// Takes the filter apart, and returns the consumer behind it.
    pub fn into_downstream(self) -> C {
        self.downstream
    }
}

impl<C, F> TrackConsumer for ObjectFilter<C, F>
where
    C: TrackConsumer,
    F: FnMut(&ObjectHeader) -> bool,
{
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let stream = item.data_stream_id().map(|id| (request_id, id));
        match &item {
            TrackItem::BeginSubgroup { data_stream_id, .. } => {
                let stream = FilteredStream {
                    begin: Some(item.clone()),
                    first_object: None,
                    drops_payload: false,
                };
                self.streams.insert((request_id, *data_stream_id), stream);
                return Ok(());
            }
            TrackItem::BeginObject { header, .. } => {
                if let Some(stream) = stream.and_then(|key| self.streams.get_mut(&key)) {
                    let first_object = *stream.first_object.get_or_insert(header.id);
                    stream.drops_payload = !(self.passes)(header);
                    if stream.drops_payload {
                        return Ok(());
                    }
                    if let Some(begin) = &stream.begin {
                        let begin = begin.clone().from_object(first_object, header.id);
                        self.downstream.consume(request_id, begin)?;
                        // Not before it was taken: the caller may try again.
                        stream.begin = None;
                    }
                }
            }
            TrackItem::ObjectPayload { .. } => {
                let stream = stream.and_then(|key| self.streams.get(&key));
                if stream.is_some_and(|stream| stream.drops_payload) {
                    return Ok(());
                }
            }
            TrackItem::EndOfSubgroup { .. } | TrackItem::Reset { .. } => {
                let stream = stream.and_then(|key| self.streams.remove(&key));
                if stream.is_some_and(|stream| stream.begin.is_some()) {
                    return Ok(());
                }
            }
            TrackItem::Datagram { header, .. } if !(self.passes)(header) => return Ok(()),
            TrackItem::PublishDone(_) => self.streams.retain(|(of, _), _| *of != request_id),
            _ => {}
        }
        self.downstream.consume(request_id, item)
    }
}
