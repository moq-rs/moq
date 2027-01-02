//! One track for many subscribers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::filter::{LocationFilter, SubscribeRange, to_subscribe_range};
use moqp::message::{
    PublishDone, PublishOk, PublishRequest, RequestError, RequestUpdateOk, SubscribeOk,
    SubscribeRequest,
};
use moqp::object::{
    DataStreamId, DeliveryTimeouts, ObjectHeader, SubgroupIdFormat, TrackConsumer, TrackItem,
};
use moqp::parameter::RequestUpdateParameters;
use moqp::property::{Extensions, TrackProperties};
use moqp::track::{AbsoluteLocation, FullTrackName};
use moqp::transport::FlowControlState;
use moqp::{Error, MoQPublishError, RequestId};

use crate::item_queue::ItemQueue;

/// How many subgroups, and how many datagrams, it remembers in case they come again.
const MAX_REMEMBERED: usize = 256;

/// One of the subscribers of a [`MoQForwarder`], which gives out these IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct SubscriberId(pub u64);

/// How much a [`MoQForwarder`] keeps for subscribers that are behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForwarderSettings {
    /// How many bytes of the track may wait. The default is 16 MiB.
    ///
    /// Each item counts once, however many subscribers wait for it. If there is more, whoever is
    /// furthest behind loses the oldest subgroup that waits. So a larger object arrives only at
    /// those who read it while it comes in.
    pub max_bytes: usize,
    /// How many datagrams may wait for one subscriber. The default is 64. If there are more, the
    /// oldest ones are dropped.
    pub max_datagrams: usize,
}

impl Default for ForwarderSettings {
    fn default() -> Self {
        Self {
            max_bytes: 16 << 20,
            max_datagrams: 64,
        }
    }
}

impl ForwarderSettings {
    /// Sets [`max_bytes`](Self::max_bytes).
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Sets [`max_datagrams`](Self::max_datagrams).
    #[must_use]
    pub fn with_max_datagrams(mut self, max_datagrams: usize) -> Self {
        self.max_datagrams = max_datagrams;
        self
    }
}

/// What waits in a [`MoQForwarder`], as
/// [`TrackItem::buffered_size`](moqp::object::TrackItem::buffered_size) counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForwarderBacklog {
    /// The bytes of the subgroups. Each item counts once, however many subscribers wait for it.
    /// This is what [`ForwarderSettings::max_bytes`] limits.
    pub subgroup_bytes: usize,
    /// How many datagrams wait. Each counts once for each subscriber.
    pub datagrams: usize,
    /// The bytes of the datagrams. Each counts once for each subscriber, although they share the
    /// payload.
    pub datagram_bytes: usize,
}

/// What a [`MoQForwarder`] tells its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ForwarderEvent {
    /// Whether any subscriber wants data now. If not, the source may pause.
    ForwardChanged(bool),
    /// The last subscriber has gone.
    Empty,
}

/// Gives one track to many subscribers.
///
/// The items of the source go into [`at`](Self::at), which returns a [`TrackConsumer`]. For each
/// subscriber, [`poll_read`](Self::poll_read) returns what to send. The session of the subscriber
/// says how that goes, and [`flow_control`](Self::flow_control) and
/// [`delivery_cancelled`](Self::delivery_cancelled) take that.
///
/// # Memory
///
/// Each subgroup is there once, with a position for each subscriber. An item is freed when the last
/// one has read it. So a slow subscriber does not hold up the others, and costs no more than
/// [`ForwarderSettings::max_bytes`].
///
/// # Live data only
///
/// Whoever comes late begins with the next object. A subscriber that asks for a fill gets the live
/// part here, and the rest from whoever keeps old objects.
///
/// # Examples
///
/// ```
/// use std::time::Instant;
///
/// use moqp::RequestId;
/// use moqp::message::SubscribeRequest;
/// use moqp::object::{
///     BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackConsumer,
///     TrackItem,
/// };
/// use moqp::track::{FullTrackName, TrackNamespace};
/// use moqp::transport::FlowControlState;
/// use moqr::MoQForwarder;
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let now = Instant::now();
///     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
///     let mut forwarder = MoQForwarder::new(track.clone());
///
///     // Two sessions have received a SUBSCRIBE for the track. Both get the answer `ok`.
///     let request = SubscribeRequest::new(track);
///     let (alice, ok) = forwarder.add_subscriber(&request).map_err(|e| e.reason_phrase)?;
///     let (bob, _) = forwarder.add_subscriber(&request).map_err(|e| e.reason_phrase)?;
///     assert_eq!(ok.largest, None);
///
///     // The source publishes one object. It is any `TrackConsumer` that writes to `at`.
///     let (source, stream) = (RequestId::Local(0), DataStreamId::new(1));
///     let header = ObjectHeader::new(0, 0).with_subgroup(0);
///     let options = BeginSubgroupOptions::default();
///     let mut track = forwarder.at(now);
///     track.begin_subgroup(source, stream, 0, SubgroupIdFormat::Zero, None, options)?;
///     track.object(source, stream, header, "today".into(), now)?;
///
///     // Both get it, on a stream that has to have room first.
///     for subscriber in [alice, bob] {
///         let Some(TrackItem::BeginSubgroup { data_stream_id: stream, .. }) =
///             forwarder.poll_read(subscriber)
///         else {
///             panic!("a stream comes first");
///         };
///         forwarder.flow_control(subscriber, stream, FlowControlState::Unblocked);
///         let object = forwarder.poll_read(subscriber);
///         assert!(matches!(object, Some(TrackItem::BeginObject { .. })));
///     }
///     Ok(())
/// }
/// ```
#[derive(Debug)]
pub struct MoQForwarder {
    full_track_name: FullTrackName,
    /// Of the track.
    extensions: Extensions,
    largest: Option<AbsoluteLocation>,
    settings: ForwarderSettings,

    subgroups: BTreeMap<SubgroupKey, Subgroup>,
    /// Those that are still open at the source.
    open: BTreeMap<(RequestId, DataStreamId), SubgroupKey>,
    bytes: usize,
    /// The source has ended.
    is_done: bool,
    /// The last complete object of each subgroup, and the datagrams. After `change_source`, the
    /// new source may send them again.
    received: BTreeMap<(u64, u64), u64>,
    received_datagrams: BTreeSet<AbsoluteLocation>,
    /// The highest NEW_GROUP_REQUEST that the source knows of and has not answered with a group.
    new_group_request: Option<u64>,

    subscribers: BTreeMap<SubscriberId, Subscriber>,
    /// When a stream that has sent nothing yet goes stale.
    deadlines: BTreeSet<(Instant, SubscriberId, DataStreamId)>,
    /// Of subgroups, streams and subscribers. None is ever used again.
    next_id: u64,

    /// What the last `ForwardChanged` has said.
    reported_forward: bool,
    is_empty_unreported: bool,
}

/// Newer subgroups have larger ones.
type SubgroupKey = u64;

#[derive(Debug)]
struct Subgroup {
    begin: TrackItem,
    begins_with_first_object: bool,
    first_object: Option<u64>,
    last_object: Option<u64>,
    /// The group and the subgroup, once there is an object.
    place: Option<(u64, u64)>,
    /// Of the publisher.
    timeouts: DeliveryTimeouts,
    /// Payload bytes that the current object still needs.
    remaining: u64,
    /// Nobody gets the current object.
    is_skipping: bool,
    complete_at: Option<Instant>,
    /// What at least one subscriber has not read yet.
    items: VecDeque<Entry>,
    /// The position of the first one of them.
    first_position: u64,
}

#[derive(Debug)]
struct Entry {
    item: TrackItem,
    /// How many will still read it.
    readers: usize,
}

impl Subgroup {
    /// What the session of a subscriber would refuse, the source should know.
    fn check(&self, header: &ObjectHeader) -> Result<(), Error> {
        let TrackItem::BeginSubgroup {
            group,
            subgroup,
            priority,
            ..
        } = &self.begin
        else {
            return Ok(());
        };
        let subgroup = match subgroup {
            SubgroupIdFormat::Zero => 0,
            SubgroupIdFormat::Present(id) => *id,
            _ => self.first_object.unwrap_or(header.id),
        };
        if header.group != *group || header.subgroup != Some(subgroup) {
            return Err(api_error("the object belongs to another subgroup"));
        }
        if header.priority != *priority {
            return Err(api_error("the objects of a subgroup have one priority"));
        }
        if self.last_object.is_some_and(|last| last >= header.id) {
            return Err(api_error("the Object IDs of a subgroup must grow"));
        }
        Ok(())
    }
    fn end_position(&self) -> u64 {
        self.first_position + self.items.len() as u64
    }

    fn entry(&mut self, position: u64) -> Option<&mut Entry> {
        let index = position.checked_sub(self.first_position)?;
        self.items.get_mut(usize::try_from(index).ok()?)
    }

    /// Returns the bytes that are free now.
    fn free(&mut self) -> usize {
        let mut freed = 0;
        while let Some(entry) = self.items.front()
            && entry.readers == 0
        {
            freed += entry.item.buffered_size();
            self.items.pop_front();
            self.first_position += 1;
        }
        freed
    }
}

#[derive(Debug)]
struct Subscriber {
    range: SubscribeRange,
    forward: bool,
    timeouts: DeliveryTimeouts,
    streams: BTreeMap<DataStreamId, Reader>,
    /// The same by subgroup. There is at most one at a time.
    by_subgroup: BTreeMap<SubgroupKey, DataStreamId>,
    /// Subgroups that it gets no more of, although they go on.
    declined: BTreeSet<SubgroupKey>,
    /// The streams that `poll_read` may read.
    ready: BTreeSet<DataStreamId>,
    /// Streams that end early.
    resets: VecDeque<(DataStreamId, ResetStreamErrorCode)>,
    datagrams: ItemQueue,
    /// Comes when all the rest has been read.
    done: Option<PublishDone>,
}

/// One subscriber on one subgroup.
#[derive(Debug)]
struct Reader {
    subgroup: SubgroupKey,
    /// Of the next item.
    position: u64,
    progress: Progress,
    is_blocked: bool,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// The subscriber does not know the stream yet.
    New,
    /// It has a header and no object, so it can still be given up without loss.
    Begun,
    HasObjects,
}

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

fn on_stream(mut item: TrackItem, id: DataStreamId) -> TrackItem {
    if let TrackItem::BeginSubgroup { data_stream_id, .. }
    | TrackItem::BeginObject { data_stream_id, .. }
    | TrackItem::ObjectPayload { data_stream_id, .. }
    | TrackItem::EndOfSubgroup { data_stream_id } = &mut item
    {
        *data_stream_id = id;
    }
    item
}

fn location_of(header: &ObjectHeader) -> AbsoluteLocation {
    AbsoluteLocation::new(header.group, header.id)
}

impl Subscriber {
    fn wants(&self, location: AbsoluteLocation) -> bool {
        self.forward && self.done.is_none() && self.range.contains(location)
    }

    /// After anything has changed that `ready` depends on.
    fn update_ready(&mut self, stream: DataStreamId, subgroups: &BTreeMap<SubgroupKey, Subgroup>) {
        let is_ready = self.streams.get(&stream).is_some_and(|reader| {
            let is_open = reader.progress == Progress::New || !reader.is_blocked;
            let end = subgroups.get(&reader.subgroup).map(Subgroup::end_position);
            is_open && end.is_some_and(|end| reader.position < end)
        });
        if is_ready {
            self.ready.insert(stream);
        } else {
            self.ready.remove(&stream);
        }
    }
}

// ---------------------------------------------------------------------------
// The track

impl MoQForwarder {
    /// Creates a forwarder for a track of our own that has no objects yet.
    pub fn new(full_track_name: FullTrackName) -> Self {
        Self::with_track(full_track_name, None, Extensions::new())
    }

    /// Creates a forwarder for a track that has begun already.
    ///
    /// `largest` and `extensions` are those of the SUBSCRIBE_OK or of the PUBLISH of the source.
    pub fn with_track(
        full_track_name: FullTrackName,
        largest: Option<AbsoluteLocation>,
        extensions: Extensions,
    ) -> Self {
        Self {
            full_track_name,
            extensions,
            largest,
            settings: ForwarderSettings::default(),
            subgroups: BTreeMap::new(),
            open: BTreeMap::new(),
            bytes: 0,
            is_done: false,
            received: BTreeMap::new(),
            received_datagrams: BTreeSet::new(),
            new_group_request: None,
            subscribers: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            next_id: 0,
            reported_forward: false,
            is_empty_unreported: false,
        }
    }

    /// Sets the limits.
    #[must_use]
    pub fn with_settings(mut self, settings: ForwarderSettings) -> Self {
        self.settings = settings;
        self
    }

    /// Returns the name of the track.
    pub fn full_track_name(&self) -> &FullTrackName {
        &self.full_track_name
    }

    /// Returns the extensions of the track.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns the Largest Object that has come.
    pub fn largest(&self) -> Option<AbsoluteLocation> {
        self.largest
    }

    /// Says that the source has more than has come here, for example because it was paused.
    pub fn update_largest(&mut self, largest: AbsoluteLocation) {
        if self.largest.is_none_or(|known| known.group < largest.group) {
            self.new_group_request = None;
        }
        self.largest = self.largest.max(Some(largest));
    }

    /// Takes the wish of a subscriber for a new group, and returns whether the source has to be
    /// asked (section 9.20.18).
    ///
    /// `group` is the largest Group ID that the subscriber knows, plus 1, or 0. The source need not
    /// be asked if it cannot begin groups on request, if there is such a group already, or if one
    /// that was asked for is still to come.
    pub fn new_group_request(&mut self, group: u64) -> bool {
        let properties = TrackProperties::try_from(&self.extensions).unwrap_or_default();
        let is_there = self.largest.is_some_and(|largest| group <= largest.group);
        let is_asked = self.new_group_request.is_some_and(|asked| asked >= group);
        if properties.dynamic_groups != Some(true) || (group != 0 && is_there) || is_asked {
            return false;
        }
        self.new_group_request = Some(group);
        true
    }

    /// Returns what waits for some subscriber.
    pub fn backlog(&self) -> ForwarderBacklog {
        let datagrams = self.subscribers.values().map(|it| &it.datagrams);
        ForwarderBacklog {
            subgroup_bytes: self.bytes,
            datagrams: datagrams.clone().map(ItemQueue::len).sum(),
            datagram_bytes: datagrams.map(ItemQueue::bytes).sum(),
        }
    }

    /// The bytes of both, from the items themselves.
    #[cfg(test)]
    pub(crate) fn counted_bytes(&self) -> usize {
        let items = self.subgroups.values().flat_map(|it| &it.items);
        let subgroups: usize = items.map(|entry| entry.item.buffered_size()).sum();
        let datagrams = self.subscribers.values().map(|it| &it.datagrams);
        subgroups + datagrams.map(ItemQueue::counted_bytes).sum::<usize>()
    }

    /// Returns whether there are no subscribers.
    pub fn is_empty(&self) -> bool {
        self.subscribers.is_empty()
    }

    /// Returns whether any subscriber wants data now.
    pub fn is_forwarding(&self) -> bool {
        self.num_forwarding_subscribers() > 0
    }

    /// Returns the number of subscribers that want data now.
    pub fn num_forwarding_subscribers(&self) -> usize {
        let subscribers = self.subscribers.values();
        let forwarding = subscribers.filter(|subscriber| subscriber.forward);
        forwarding
            .filter(|subscriber| subscriber.done.is_none())
            .count()
    }

    /// Returns the next event for the source.
    pub fn poll_event(&mut self) -> Option<ForwarderEvent> {
        let forward = self.is_forwarding();
        if !self.is_done && forward != self.reported_forward {
            self.reported_forward = forward;
            return Some(ForwarderEvent::ForwardChanged(forward));
        }
        std::mem::take(&mut self.is_empty_unreported).then_some(ForwarderEvent::Empty)
    }

    /// Returns when to call [`handle_timeout`](Self::handle_timeout): the earliest time at which
    /// something that waits goes stale.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.deadlines.first().map(|(at, ..)| *at)
    }

    /// Gives up the subgroups that are older than the delivery timeouts allow, and of which nothing
    /// was sent.
    ///
    /// Those that have begun are for the session of the subscriber to judge.
    pub fn handle_timeout(&mut self, now: Instant) {
        while let Some((at, id, stream)) = self.deadlines.first().copied()
            && at <= now
        {
            self.stop(id, stream, ResetStreamErrorCode::DELIVERY_TIMEOUT, true);
        }
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

// ---------------------------------------------------------------------------
// The subscribers

impl MoQForwarder {
    /// Adds the subscriber of a SUBSCRIBE for this track. Returns its ID and the answer.
    ///
    /// # Errors
    ///
    /// Returns the refusal for the subscriber if the track has ended, or if its filter ends before
    /// it begins.
    pub fn add_subscriber(
        &mut self,
        request: &SubscribeRequest,
    ) -> Result<(SubscriberId, SubscribeOk), RequestError> {
        let params = &request.params;
        let filter = params.filter.unwrap_or(LocationFilter::None);
        let subscriber = Subscriber {
            range: self.range(filter)?,
            forward: params.forward.unwrap_or(true),
            timeouts: DeliveryTimeouts::new(
                params.object_delivery_timeout,
                params.subgroup_delivery_timeout,
            ),
            ..Self::new_subscriber()
        };
        let id = self.insert(subscriber)?;
        let mut ok = SubscribeOk::default();
        ok.largest = self.largest;
        ok.extensions = self.extensions.clone();
        Ok((id, ok))
    }

    /// Adds a subscriber that the track is offered to with
    /// [`publish_request`](Self::publish_request).
    ///
    /// `forward` is whether it gets objects before its answer. The answer goes to
    /// [`publish_ok`](Self::publish_ok).
    pub fn add_publish_subscriber(&mut self, forward: bool) -> Result<SubscriberId, RequestError> {
        self.insert(Subscriber {
            forward,
            ..Self::new_subscriber()
        })
    }

    /// Returns a PUBLISH for this track, as it is now.
    pub fn publish_request(&self) -> PublishRequest {
        let mut request = PublishRequest::new(self.full_track_name.clone());
        request.largest = self.largest;
        request.extensions = self.extensions.clone();
        request
    }

    fn new_subscriber() -> Subscriber {
        Subscriber {
            range: SubscribeRange::EVERYTHING,
            forward: true,
            timeouts: DeliveryTimeouts::default(),
            streams: BTreeMap::new(),
            by_subgroup: BTreeMap::new(),
            declined: BTreeSet::new(),
            ready: BTreeSet::new(),
            resets: VecDeque::new(),
            datagrams: ItemQueue::default(),
            done: None,
        }
    }

    fn insert(&mut self, subscriber: Subscriber) -> Result<SubscriberId, RequestError> {
        if self.is_done {
            let code = RequestErrorCode::DOES_NOT_EXIST;
            return Err(RequestError::new(code, "the track has ended"));
        }
        let id = SubscriberId(self.next_id());
        self.subscribers.insert(id, subscriber);
        self.is_empty_unreported = false;
        Ok(id)
    }

    fn range(&self, filter: LocationFilter) -> Result<SubscribeRange, RequestError> {
        let range = to_subscribe_range(filter, self.largest);
        if range.start > range.end {
            let code = RequestErrorCode::INVALID_RANGE;
            return Err(RequestError::new(code, "the end is before the start"));
        }
        Ok(range)
    }

    /// Takes the answer of a subscriber to a PUBLISH.
    ///
    /// At draft 22 it says nothing, and a REQUEST_UPDATE follows.
    pub fn publish_ok(&mut self, id: SubscriberId, ok: &PublishOk) -> Result<(), RequestError> {
        let mut params = RequestUpdateParameters::default();
        params.filter = ok.params.filter;
        params.forward = ok.params.forward;
        params.object_delivery_timeout = ok.params.object_delivery_timeout;
        params.subgroup_delivery_timeout = ok.params.subgroup_delivery_timeout;
        self.request_update(id, &params).map(|_| ())
    }

    /// Changes the subscription of a subscriber, for a REQUEST_UPDATE.
    ///
    /// The filter counts for the objects that come from now on. After an error, nothing has
    /// changed.
    pub fn request_update(
        &mut self,
        id: SubscriberId,
        params: &RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, RequestError> {
        let range = params.filter.map(|filter| self.range(filter)).transpose()?;
        let Some(subscriber) = self.subscribers.get_mut(&id) else {
            return Err(Error::UnknownId.into());
        };
        subscriber.range = range.unwrap_or(subscriber.range);
        subscriber.forward = params.forward.unwrap_or(subscriber.forward);
        if params.forward == Some(true) {
            // It asks again.
            subscriber.declined.clear();
        }
        let timeouts = &mut subscriber.timeouts;
        timeouts.object = params.object_delivery_timeout.or(timeouts.object);
        timeouts.subgroup = params.subgroup_delivery_timeout.or(timeouts.subgroup);
        let streams: Vec<_> = subscriber.streams.keys().copied().collect();
        let is_paused = !subscriber.forward;
        for stream in streams {
            if is_paused {
                // The rest would have a gap, so it is another stream later (11.3.2).
                self.stop(id, stream, ResetStreamErrorCode::CANCELLED, false);
            } else {
                self.update_deadline(id, stream);
            }
        }
        if is_paused && let Some(subscriber) = self.subscribers.get_mut(&id) {
            subscriber.datagrams.take();
        }
        let mut ok = RequestUpdateOk::default();
        ok.largest = self.largest;
        Ok(ok)
    }

    /// Removes a subscriber that has gone, or whose session has. Nothing more comes for it.
    pub fn remove_subscriber(&mut self, id: SubscriberId) {
        let Some(subscriber) = self.subscribers.get(&id) else {
            return;
        };
        let streams: Vec<_> = subscriber.streams.keys().copied().collect();
        for stream in streams {
            self.stop(id, stream, ResetStreamErrorCode::CANCELLED, false);
        }
        self.subscribers.remove(&id);
        self.is_empty_unreported = self.subscribers.is_empty();
    }

    /// Says whether a stream can take more objects, as the session of the subscriber reports it.
    ///
    /// A new stream is blocked until then. [`poll_read`](Self::poll_read) leaves out those that are
    /// blocked.
    pub fn flow_control(
        &mut self,
        id: SubscriberId,
        stream: DataStreamId,
        state: FlowControlState,
    ) {
        if let Some(subscriber) = self.subscribers.get_mut(&id)
            && let Some(reader) = subscriber.streams.get_mut(&stream)
        {
            reader.is_blocked = state == FlowControlState::Blocked;
            subscriber.update_ready(stream, &self.subgroups);
        }
    }

    /// Returns who has begun to read this stream of the source, and on which streams.
    ///
    /// Their sessions need to know when its last object has come, with
    /// [`Command::SubgroupComplete`](moqp::Command::SubgroupComplete). That starts a delivery
    /// timeout, even if they are not that far yet.
    pub fn readers_of(
        &self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
    ) -> Vec<(SubscriberId, DataStreamId)> {
        let Some(key) = self.open.get(&(request_id, data_stream_id)) else {
            return Vec::new();
        };
        let readers = self.subscribers.iter().filter_map(|(id, subscriber)| {
            let stream = subscriber.by_subgroup.get(key)?;
            let reader = subscriber.streams.get(stream)?;
            (reader.progress != Progress::New).then_some((*id, *stream))
        });
        readers.collect()
    }

    /// Returns when the last object of this stream has come, or `None` if there may be more.
    pub fn completed_at(&self, id: SubscriberId, stream: DataStreamId) -> Option<Instant> {
        let reader = self.subscribers.get(&id)?.streams.get(&stream)?;
        self.subgroups.get(&reader.subgroup)?.complete_at
    }

    /// Says that the session has ended this stream, because of a timeout, or because the subscriber
    /// does not want it.
    ///
    /// The subscriber gets no more of this subgroup, unless it asks with a REQUEST_UPDATE that has
    /// `forward`.
    pub fn delivery_cancelled(&mut self, id: SubscriberId, stream: DataStreamId) {
        self.stop(id, stream, ResetStreamErrorCode::CANCELLED, true);
        if let Some(subscriber) = self.subscribers.get_mut(&id) {
            subscriber.resets.retain(|(reset, _)| *reset != stream);
        }
    }

    /// Returns what to send to the subscriber next, on any stream that is not blocked.
    ///
    /// After [`TrackItem::PublishDone`], the subscriber is gone.
    pub fn poll_read(&mut self, id: SubscriberId) -> Option<TrackItem> {
        let subscriber = self.subscribers.get_mut(&id)?;
        if let Some((data_stream_id, code)) = subscriber.resets.pop_front() {
            return Some(TrackItem::Reset {
                data_stream_id,
                code,
            });
        }
        if let Some(datagram) = subscriber.datagrams.pop() {
            return Some(datagram);
        }
        if let Some(stream) = subscriber.ready.first().copied() {
            return self.read(id, stream);
        }
        if subscriber.streams.is_empty()
            && let Some(done) = subscriber.done.take()
        {
            self.remove_subscriber(id);
            return Some(TrackItem::PublishDone(done));
        }
        None
    }

    /// Returns the next item of one stream, even if it is blocked.
    ///
    /// This is for programs that have a task for each stream, which knows itself when there is
    /// room. [`poll_read`](Self::poll_read) tells which streams begin.
    pub fn poll_stream(&mut self, id: SubscriberId, stream: DataStreamId) -> Option<TrackItem> {
        let subscriber = self.subscribers.get_mut(&id)?;
        let mut resets = subscriber.resets.iter();
        if let Some(index) = resets.position(|(reset, _)| *reset == stream) {
            let (data_stream_id, code) = subscriber.resets.remove(index)?;
            return Some(TrackItem::Reset {
                data_stream_id,
                code,
            });
        }
        self.read(id, stream)
    }

    fn read(&mut self, id: SubscriberId, stream: DataStreamId) -> Option<TrackItem> {
        let subscriber = self.subscribers.get_mut(&id)?;
        let reader = subscriber.streams.get_mut(&stream)?;
        let subgroup = self.subgroups.get_mut(&reader.subgroup)?;
        let first_object = subgroup.first_object;
        let entry = subgroup.entry(reader.position)?;
        let item = entry.item.clone();
        if reader.progress == Progress::New {
            reader.progress = Progress::Begun;
            reader.is_blocked = true;
            let mut begin = subgroup.begin.clone();
            // It is always an object.
            if let (TrackItem::BeginObject { header, .. }, Some(first)) = (&item, first_object) {
                begin = begin.from_object(first, header.id);
            }
            subscriber.update_ready(stream, &self.subgroups);
            return Some(on_stream(begin, stream));
        }
        entry.readers -= 1;
        reader.position += 1;
        let key = reader.subgroup;
        if reader.progress == Progress::Begun {
            reader.progress = Progress::HasObjects;
            if let Some(at) = reader.deadline.take() {
                self.deadlines.remove(&(at, id, stream));
            }
        }
        if matches!(item, TrackItem::EndOfSubgroup { .. }) {
            subscriber.streams.remove(&stream);
            subscriber.by_subgroup.remove(&key);
        }
        subscriber.update_ready(stream, &self.subgroups);
        self.free(key);
        Some(on_stream(item, stream))
    }

    /// The subscriber reads no more of this stream. If it knows the stream, it gets a reset.
    /// `declines`: nor of a later stream with the same subgroup.
    fn stop(
        &mut self,
        id: SubscriberId,
        stream: DataStreamId,
        code: ResetStreamErrorCode,
        declines: bool,
    ) {
        let Some(subscriber) = self.subscribers.get_mut(&id) else {
            return;
        };
        let Some(reader) = subscriber.streams.remove(&stream) else {
            return;
        };
        subscriber.by_subgroup.remove(&reader.subgroup);
        subscriber.ready.remove(&stream);
        if reader.progress != Progress::New {
            subscriber.resets.push_back((stream, code));
        }
        if let Some(at) = reader.deadline {
            self.deadlines.remove(&(at, id, stream));
        }
        if let Some(subgroup) = self.subgroups.get_mut(&reader.subgroup) {
            if declines && subgroup.complete_at.is_none() {
                subscriber.declined.insert(reader.subgroup);
            }
            for position in reader.position..subgroup.end_position() {
                if let Some(entry) = subgroup.entry(position) {
                    entry.readers -= 1;
                }
            }
        }
        self.free(reader.subgroup);
    }

    /// Frees what nobody waits for, and the subgroup if there will be no more.
    fn free(&mut self, key: SubgroupKey) {
        let Some(subgroup) = self.subgroups.get_mut(&key) else {
            return;
        };
        self.bytes -= subgroup.free();
        if subgroup.complete_at.is_some() && subgroup.items.is_empty() {
            self.subgroups.remove(&key);
        }
    }

    fn update_deadline(&mut self, id: SubscriberId, stream: DataStreamId) {
        let Some(subscriber) = self.subscribers.get_mut(&id) else {
            return;
        };
        let timeouts = subscriber.timeouts;
        let Some(reader) = subscriber.streams.get_mut(&stream) else {
            return;
        };
        let Some(subgroup) = self.subgroups.get_mut(&reader.subgroup) else {
            return;
        };
        if let Some(at) = reader.deadline.take() {
            self.deadlines.remove(&(at, id, stream));
        }
        if reader.progress == Progress::HasObjects {
            return;
        }
        let timeouts = subgroup.timeouts.effective(timeouts);
        let complete_at = subgroup.complete_at;
        // The first object is the oldest one.
        let object = match subgroup.entry(reader.position).map(|entry| &entry.item) {
            Some(TrackItem::BeginObject { at, .. }) => timeouts.object_deadline(*at),
            _ => None,
        };
        let subgroup = complete_at.and_then(|at| timeouts.subgroup_deadline(at));
        reader.deadline = [object, subgroup].into_iter().flatten().min();
        if let Some(at) = reader.deadline {
            self.deadlines.insert((at, id, stream));
        }
    }
}

// ---------------------------------------------------------------------------
// The source

/// A [`MoQForwarder`] at one moment, from [`at`](MoQForwarder::at). It takes the
/// items of the source.
#[derive(Debug)]
pub struct ForwarderAt<'a> {
    forwarder: &'a mut MoQForwarder,
    now: Instant,
}

impl MoQForwarder {
    /// Returns the side for the source, which takes items that come at `now`.
    pub fn at(&mut self, now: Instant) -> ForwarderAt<'_> {
        ForwarderAt {
            forwarder: self,
            now,
        }
    }

    /// Lets another source take over, for example because the publisher has gone.
    ///
    /// The subscriptions go on. Streams that are open are reset, and what the new source sends
    /// again is left out.
    pub fn change_source(&mut self) {
        for key in std::mem::take(&mut self.open).into_values() {
            self.reset_subgroup(key, ResetStreamErrorCode::CANCELLED);
        }
        // It knows nothing of the requests.
        self.new_group_request = None;
    }

    fn remember_object(&mut self, header: &ObjectHeader) {
        if let Some(subgroup) = header.subgroup {
            let last = self.received.entry((header.group, subgroup)).or_default();
            *last = header.id.max(*last);
            if self.received.len() > MAX_REMEMBERED {
                self.received.pop_first();
            }
        }
    }

    fn begin_subgroup(&mut self, source: (RequestId, DataStreamId), begin: TrackItem) {
        let options = match &begin {
            TrackItem::BeginSubgroup { options, .. } => *options,
            _ => return,
        };
        let mut timeouts = DeliveryTimeouts::default();
        timeouts.override_with(&self.extensions);
        let key = self.next_id();
        self.open.insert(source, key);
        let subgroup = Subgroup {
            begin,
            begins_with_first_object: options.begins_with_first_object,
            first_object: None,
            last_object: None,
            place: None,
            timeouts,
            remaining: 0,
            is_skipping: false,
            complete_at: None,
            items: VecDeque::new(),
            first_position: 0,
        };
        self.subgroups.insert(key, subgroup);
    }

    fn source_subgroup(
        &mut self,
        source: (RequestId, DataStreamId),
    ) -> Result<(SubgroupKey, &mut Subgroup), Error> {
        let key = *self.open.get(&source).ok_or(Error::UnknownId)?;
        let subgroup = self.subgroups.get_mut(&key).ok_or(Error::UnknownId)?;
        Ok((key, subgroup))
    }

    fn begin_object(
        &mut self,
        source: (RequestId, DataStreamId),
        header: &ObjectHeader,
        length: u64,
        item: Option<TrackItem>,
    ) -> Result<(), Error> {
        let place = header.subgroup.map(|subgroup| (header.group, subgroup));
        let last = place.and_then(|place| self.received.get(&place));
        let is_known = last.is_some_and(|last| *last >= header.id);
        let (key, subgroup) = self.source_subgroup(source)?;
        if subgroup.remaining > 0 {
            return Err(api_error("the object before is not complete"));
        }
        subgroup.check(header)?;
        subgroup.remaining = length;
        subgroup.last_object = Some(header.id);
        subgroup.place = place;
        let position = subgroup.end_position();
        if subgroup.first_object.is_none() {
            subgroup.first_object = Some(header.id);
            if subgroup.begins_with_first_object {
                subgroup.timeouts.override_with(&header.extensions);
            }
        }
        subgroup.is_skipping = is_known;
        let Some(item) = item.filter(|_| !is_known) else {
            subgroup.is_skipping = true;
            return Ok(());
        };
        let location = location_of(header);
        self.update_largest(location);
        if length == 0 {
            self.remember_object(header);
        }

        let (mut new, mut ended) = (Vec::new(), Vec::new());
        for (id, subscriber) in &self.subscribers {
            let wants = subscriber.wants(location);
            match subscriber.by_subgroup.get(&key) {
                Some(stream) if !wants => ended.push((*id, *stream)),
                None if wants && !subscriber.declined.contains(&key) => new.push(*id),
                _ => {}
            }
        }
        for (id, stream) in ended {
            // The filter ends before this object, so the subgroup is not complete (11.3.2).
            self.stop(id, stream, ResetStreamErrorCode::CANCELLED, false);
        }
        for id in &new {
            let stream = DataStreamId::new(self.next_id());
            let reader = Reader {
                subgroup: key,
                position,
                progress: Progress::New,
                is_blocked: true,
                deadline: None,
            };
            if let Some(subscriber) = self.subscribers.get_mut(id) {
                subscriber.streams.insert(stream, reader);
                subscriber.by_subgroup.insert(key, stream);
            }
        }
        self.push(key, item);
        for id in new {
            let subscriber = self.subscribers.get(&id);
            let stream = subscriber.and_then(|s| s.by_subgroup.get(&key).copied());
            if let Some(stream) = stream {
                self.update_deadline(id, stream);
            }
        }
        self.make_room();
        Ok(())
    }

    /// For all who read this subgroup.
    fn push(&mut self, key: SubgroupKey, item: TrackItem) {
        let Some(subgroup) = self.subgroups.get_mut(&key) else {
            return;
        };
        let has_key = |subscriber: &&Subscriber| subscriber.by_subgroup.contains_key(&key);
        let readers = self.subscribers.values().filter(has_key).count();
        self.bytes += item.buffered_size();
        subgroup.items.push_back(Entry { item, readers });
        for subscriber in self.subscribers.values_mut() {
            if let Some(stream) = subscriber.by_subgroup.get(&key).copied() {
                subscriber.update_ready(stream, &self.subgroups);
            }
        }
        self.free(key);
    }

    /// As long as there is too much, those who wait for the oldest item give up its subgroup.
    fn make_room(&mut self) {
        while self.bytes > self.settings.max_bytes {
            let mut subgroups = self.subgroups.iter();
            let Some((key, subgroup)) = subgroups.find(|(_, s)| !s.items.is_empty()) else {
                return;
            };
            let (key, position) = (*key, subgroup.first_position);
            let behind = self.subscribers.iter().filter_map(|(id, subscriber)| {
                let stream = *subscriber.by_subgroup.get(&key)?;
                (subscriber.streams.get(&stream)?.position == position).then_some((*id, stream))
            });
            for (id, stream) in behind.collect::<Vec<_>>() {
                self.stop(id, stream, ResetStreamErrorCode::TOO_FAR_BEHIND, true);
            }
        }
    }

    fn object_payload(
        &mut self,
        source: (RequestId, DataStreamId),
        length: usize,
        item: TrackItem,
    ) -> Result<(), Error> {
        let (key, subgroup) = self.source_subgroup(source)?;
        let Some(remaining) = subgroup.remaining.checked_sub(length as u64) else {
            return Err(api_error("the payload is longer than its object"));
        };
        subgroup.remaining = remaining;
        if subgroup.is_skipping {
            return Ok(());
        }
        if remaining == 0
            && let (Some(id), Some(place)) = (subgroup.last_object, subgroup.place)
        {
            let header = ObjectHeader::new(place.0, id).with_subgroup(place.1);
            self.remember_object(&header);
        }
        self.push(key, item);
        self.make_room();
        Ok(())
    }

    fn end_of_subgroup(
        &mut self,
        source: (RequestId, DataStreamId),
        now: Instant,
        item: TrackItem,
    ) -> Result<(), Error> {
        let (key, subgroup) = self.source_subgroup(source)?;
        if subgroup.remaining > 0 {
            return Err(api_error("the last object is not complete"));
        }
        subgroup.complete_at = Some(now);
        self.open.remove(&source);
        let mut waiting = Vec::new();
        for (id, subscriber) in &mut self.subscribers {
            subscriber.declined.remove(&key);
            waiting.extend(
                subscriber
                    .by_subgroup
                    .get(&key)
                    .map(|stream| (*id, *stream)),
            );
        }
        self.push(key, item);
        for (id, stream) in waiting {
            self.update_deadline(id, stream);
        }
        self.make_room();
        Ok(())
    }

    /// The source has given up this stream, and so does everybody.
    fn reset_subgroup(&mut self, key: SubgroupKey, code: ResetStreamErrorCode) {
        let readers = self.subscribers.iter().filter_map(|(id, subscriber)| {
            let stream = subscriber.by_subgroup.get(&key)?;
            Some((*id, *stream))
        });
        for (id, stream) in readers.collect::<Vec<_>>() {
            self.stop(id, stream, code, false);
        }
        for subscriber in self.subscribers.values_mut() {
            subscriber.declined.remove(&key);
        }
        self.subgroups.remove(&key);
    }

    fn datagram(&mut self, header: &ObjectHeader, item: &TrackItem) {
        let location = location_of(header);
        if !self.received_datagrams.insert(location) {
            return;
        }
        if self.received_datagrams.len() > MAX_REMEMBERED {
            self.received_datagrams.pop_first();
        }
        self.update_largest(location);
        let max = self.settings.max_datagrams;
        for subscriber in self.subscribers.values_mut() {
            if subscriber.wants(location) {
                subscriber.datagrams.push(item.clone());
                if subscriber.datagrams.len() > max {
                    subscriber.datagrams.pop();
                }
            }
        }
    }

    fn publish_done(&mut self, done: &PublishDone) {
        self.is_done = true;
        for key in std::mem::take(&mut self.open).into_values() {
            self.reset_subgroup(key, ResetStreamErrorCode::CANCELLED);
        }
        for subscriber in self.subscribers.values_mut() {
            subscriber.done = Some(done.clone());
        }
    }
}

impl ForwarderAt<'_> {
    /// Takes the header of an object that nobody gets, because it is known not to exist.
    ///
    /// This is instead of a [`TrackItem::BeginObject`]. The payload may follow as always.
    pub fn skip_object(
        &mut self,
        request_id: RequestId,
        data_stream_id: DataStreamId,
        header: &ObjectHeader,
        length: u64,
    ) -> Result<(), Error> {
        let source = (request_id, data_stream_id);
        self.forwarder.begin_object(source, header, length, None)
    }
}

/// The source may be a session, an application or a filter. PUBLISH_DONE is the last item, and
/// streams that are still open then are reset. Fills and FETCHes have no place here.
impl TrackConsumer for ForwarderAt<'_> {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let forwarder = &mut *self.forwarder;
        if forwarder.is_done {
            return Err(api_error("the track has ended"));
        }
        let source = |data_stream_id: &DataStreamId| (request_id, *data_stream_id);
        match &item {
            TrackItem::BeginSubgroup { data_stream_id, .. } => {
                let source = source(data_stream_id);
                if forwarder.open.contains_key(&source) {
                    return Err(Error::IdInUse);
                }
                forwarder.begin_subgroup(source, item);
                Ok(())
            }
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                ..
            } => {
                let (source, header, length) = (source(data_stream_id), header.clone(), *length);
                forwarder.begin_object(source, &header, length, Some(item))
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => forwarder.object_payload(source(data_stream_id), payload.len(), item),
            TrackItem::EndOfSubgroup { data_stream_id } => {
                forwarder.end_of_subgroup(source(data_stream_id), self.now, item)
            }
            TrackItem::Reset {
                data_stream_id,
                code,
            } => {
                let key = forwarder.open.remove(&source(data_stream_id));
                forwarder.reset_subgroup(key.ok_or(Error::UnknownId)?, *code);
                Ok(())
            }
            TrackItem::Datagram { header, .. } => {
                forwarder.datagram(header, &item);
                Ok(())
            }
            TrackItem::PublishDone(done) => {
                forwarder.publish_done(done);
                Ok(())
            }
            _ => Err(api_error("a forwarder takes only live data")),
        }
    }
}
