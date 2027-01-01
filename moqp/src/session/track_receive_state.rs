//! The data of our subscriptions: track aliases, subgroup streams, datagrams.
//!
//! The header of a stream only has a Track Alias (3.1.3). Several subscriptions
//! to one track may share it. Each object then goes to those whose filters
//! select it, and PUBLISH_DONE cannot count the streams of one of them. If the
//! application pauses one of them, a stream goes on for the others until it
//! reaches its limit.
//!
//! Streams of a paused subscription stay open, and the peer can only open so many. So that the
//! other tracks can go on, the oldest ones are given up if there are too many for too long.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::bidi_stream_control::{Request, Track};
use super::fetch::FetchData;
use super::fetch_stream::ExpectedFetch;
use super::streams::PeerStream;
use super::{MoQSession, api_error};
use crate::codec::{MoQObjectStreamCodec, ObjectStreamItem};
use crate::compat18::{must_trim, object_starts_with_payload};
use crate::consumers::ITEM_BYTES;
use crate::framer::{FrameType, SubgroupHeader};
use crate::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::timers::TimerId;
use crate::{
    AbsoluteLocation, BeginSubgroupOptions, DataStreamId, Error, Fetch, FlowControlState,
    FullTrackName, GroupOrder, LocationFilter, MoQStatsEvent, ObjectHeader, PublishDone,
    PublishDoneStatusCode, RangeFilters, RequestId, ResetStreamErrorCode, SessionCloseErrorCode,
    StreamId, SubgroupIdFormat, SubscribeRange, Timed, TrackData, TrackItem, TrackProperties,
    TransportAction,
};

/// Aliases that were in use. What still arrives for them is not wanted.
const MAX_ENDED_ALIASES: usize = 256;

// Datagrams that nobody can take yet. moxygen has the first two numbers.
pub(crate) const MAX_HELD_DATAGRAM_ALIASES: usize = 10;
pub(crate) const MAX_HELD_DATAGRAMS: usize = 30;
pub(crate) const MAX_HELD_DATAGRAM_BYTES: usize = 1 << 20;

/// Streams with data that nobody can take yet, whether they have ended or not. `BufferingThresholds`
/// is for their bytes, but one that has ended cannot be held back.
pub(crate) const MAX_HELD_STREAMS: usize = 1024;

#[derive(Debug, Default)]
pub(super) struct SubscribeTrackReceiveState {
    track_alias: Option<u64>,
    /// Another subscription has, or had, the same alias.
    shares_alias: bool,
    /// The peer sends more than we asked for.
    trims: bool,
    /// With our alias, whether they have ended or not.
    streams_received: u64,
    /// And those of fills.
    pub(super) open_streams: BTreeSet<StreamId>,
    /// From the answer, or from the PUBLISH.
    pub(super) largest: Option<AbsoluteLocation>,
    pub(super) default_group_order: Option<GroupOrder>,
    /// For range filters.
    default_priority: Option<u8>,
    pub(super) has_dynamic_groups: bool,
    // Draft 18 only.
    /// FETCHes of ours that stand in for a fill, and that have not ended.
    pub(super) fill_fetches: BTreeSet<RequestId>,
    /// One that has to wait for SUBSCRIBE_OK.
    pub(super) fill_after_ok: Option<Fetch>,
    /// One that failed before SUBSCRIBE_OK.
    pub(super) failed_fill: Option<ResetStreamErrorCode>,
    /// The larger delivery timeout of the track.
    pub(super) delivery_timeout: Option<Duration>,
    pub(super) publish_done: Option<PublishDone>,
    /// When it came.
    pub(super) publish_done_at: Option<Instant>,
    /// From PUBLISH_DONE. `None`: the publisher does not know.
    pub(super) stream_count: Option<u64>,
    /// We have waited long enough for new streams. Only the open ones go on.
    pub(super) is_final: bool,
}

impl SubscribeTrackReceiveState {
    pub(super) fn set_properties(&mut self, properties: &TrackProperties) {
        self.delivery_timeout = properties
            .object_delivery_timeout
            .max(properties.subgroup_delivery_timeout);
        self.default_group_order = properties.default_publisher_group_order;
        self.default_priority = properties.default_publisher_priority;
        self.has_dynamic_groups = properties.dynamic_groups == Some(true);
    }

    /// Whether something has to come that has not begun.
    pub(super) fn misses_streams(&self) -> bool {
        let misses_some = |count| self.streams_received < count;
        !self.fill_fetches.is_empty() || self.stream_count.is_some_and(misses_some)
    }

    /// Whether every stream that PUBLISH_DONE counted has come and gone. With a
    /// shared alias, nobody can tell which ones it counted.
    pub(super) fn is_complete(&self) -> bool {
        let has_all = |count| self.streams_received >= count;
        let is_counted = !self.shares_alias && self.stream_count.is_some_and(has_all);
        self.open_streams.is_empty()
            && self.fill_fetches.is_empty()
            && (self.is_final || is_counted)
    }
}

/// Which track an alias stands for.
#[derive(Debug, Default)]
pub(super) struct TrackAliases {
    live: HashMap<u64, TrackAlias>,
    /// And when.
    ended: VecDeque<(u64, Instant)>,
}

impl TrackAliases {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.live.len()
    }
}

#[derive(Debug)]
struct TrackAlias {
    full_track_name: FullTrackName,
    /// The subscriptions that share it.
    requests: Vec<RequestId>,
}

/// What to do with data that has an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// Somebody takes it.
    Deliver,
    /// The application has not accepted the PUBLISH yet.
    WaitForAnswer,
    /// The message with the alias may still be under way.
    WaitForAlias,
    Discard,
}

/// What a data stream carries.
#[derive(Debug)]
pub(super) enum DataHeader {
    Subgroup(SubgroupHeader),
    /// A FETCH or a fill.
    Fetch(ExpectedFetch),
}

/// Objects that the peer sends.
#[derive(Debug)]
pub(super) struct DataStream {
    pub(super) codec: MoQObjectStreamCodec,
    header: DataHeader,
    pub(super) data_stream_id: DataStreamId,
    /// We have looked up who wants it.
    is_started: bool,
    /// Nobody can take the data yet, so a subgroup is in `held`, and a fill in `codec`.
    pub(super) is_held: bool,
    held: VecDeque<(ObjectStreamItem, Instant)>,
    /// Bytes in `codec`, if they count in `bytes`.
    pub(super) unread: usize,
    /// Draft 18, for a fill: what is outside was not asked for.
    pub(super) takes: Option<SubscribeRange>,
    end: Option<StreamEnd>,
    /// At draft 18: its payload has not begun.
    object: Option<(ObjectHeader, u64)>,
    /// An object was there.
    has_objects: bool,
    pub(super) receivers: Vec<Receiver>,
    /// Held, or not taken by the application yet.
    pub(super) bytes: usize,
    /// We stopped reading it.
    paused: bool,
    /// Nobody takes the data now: it is in `unread_streams`.
    unread_since: Option<Instant>,
}

/// A request that has seen the beginning of the stream.
#[derive(Debug)]
pub(super) struct Receiver {
    pub(super) request_id: RequestId,
    /// It gets the object that arrives now.
    pub(super) takes_object: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum StreamEnd {
    Fin,
    Reset(ResetStreamErrorCode),
}

/// A datagram that nobody can take yet.
#[derive(Debug)]
struct HeldDatagram {
    header: ObjectHeader,
    payload: Bytes,
    last_in_group: bool,
    at: Instant,
}

#[derive(Debug, Default)]
pub(super) struct HeldDatagrams {
    /// By alias, the oldest alias first.
    aliases: VecDeque<(u64, Vec<HeldDatagram>)>,
    bytes: usize,
}

impl HeldDatagrams {
    fn take(&mut self, alias: u64) -> Vec<HeldDatagram> {
        let find = |(other, _): &(u64, _)| *other == alias;
        let Some(index) = self.aliases.iter().position(find) else {
            return Vec::new();
        };
        let datagrams = self.aliases.remove(index).map(|(_, datagrams)| datagrams);
        let datagrams = datagrams.unwrap_or_default();
        self.bytes -= datagrams.iter().map(HeldDatagram::bytes).sum::<usize>();
        datagrams
    }

    fn retain(&mut self, alias: u64, keep: impl Fn(&HeldDatagram) -> bool) {
        for (_, datagrams) in self.aliases.iter_mut().filter(|(other, _)| *other == alias) {
            datagrams.retain(|datagram| {
                let keep = keep(datagram);
                if !keep {
                    self.bytes -= datagram.bytes();
                }
                keep
            });
        }
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// `false`: there is no room.
    fn push(&mut self, alias: u64, datagram: HeldDatagram) -> bool {
        if self.bytes + datagram.bytes() > MAX_HELD_DATAGRAM_BYTES {
            return false;
        }
        let find = |(other, _): &(u64, _)| *other == alias;
        let index = match self.aliases.iter().position(find) {
            Some(index) => index,
            None => {
                // The oldest one has waited the longest, and in vain.
                if self.aliases.len() >= MAX_HELD_DATAGRAM_ALIASES
                    && let Some(&(oldest, _)) = self.aliases.front()
                {
                    self.take(oldest);
                }
                self.aliases.push_back((alias, Vec::new()));
                self.aliases.len() - 1
            }
        };
        let datagrams = &mut self.aliases[index].1;
        if datagrams.len() >= MAX_HELD_DATAGRAMS {
            return false;
        }
        self.bytes += datagram.bytes();
        datagrams.push(datagram);
        true
    }
}

impl HeldDatagram {
    fn bytes(&self) -> usize {
        ITEM_BYTES + self.payload.len() + self.header.extensions.len()
    }
}

/// Data for the application, and which stream it came from.
#[derive(Debug)]
pub(super) struct QueuedData {
    data: Timed<TrackData>,
    stream_id: Option<StreamId>,
    bytes: usize,
}

/// What waits for an application that has paused a request.
#[derive(Debug, Default)]
pub(super) struct PausedData {
    queue: Vec<QueuedData>,
    bytes: usize,
    /// Streams in `queue` that go on: how much they have there, and whether they are subgroups of
    /// which the application knows nothing.
    open: HashMap<DataStreamId, (usize, bool)>,
    /// Subgroups that have ended. The oldest one is first.
    ended: VecDeque<(DataStreamId, usize)>,
    ended_bytes: usize,
}

impl PausedData {
    pub(super) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn push(&mut self, queued: QueuedData) {
        let item = &queued.data.message.item;
        if let Some(data_stream_id) = item.data_stream_id() {
            let (bytes, is_unseen) = self.open.entry(data_stream_id).or_default();
            *bytes += queued.bytes;
            let has_ended = match item {
                TrackItem::BeginSubgroup { .. } => {
                    *is_unseen = true;
                    false
                }
                TrackItem::EndOfSubgroup { .. } => true,
                // Maybe of a FETCH, if it is one that the application knows.
                TrackItem::Reset { .. } => *is_unseen,
                _ => false,
            };
            if has_ended {
                self.ended_bytes += *bytes;
                self.ended.push_back((data_stream_id, *bytes));
            }
            if item.is_end_of_stream() {
                self.open.remove(&data_stream_id);
            }
        }
        self.bytes += queued.bytes;
        self.queue.push(queued);
    }

    /// Throws away what is here of these streams. Returns how many bytes that was. The application
    /// is only told about those that it knows.
    fn give_up(&mut self, streams: &BTreeSet<DataStreamId>) -> usize {
        let before = self.bytes;
        let mut unseen = HashSet::new();
        let mut bytes = 0;
        self.queue.retain_mut(|queued| {
            let item = &mut queued.data.message.item;
            let Some(data_stream_id) = item.data_stream_id().filter(|id| streams.contains(id))
            else {
                bytes += queued.bytes;
                return true;
            };
            match item {
                TrackItem::BeginSubgroup { .. } => {
                    unseen.insert(data_stream_id);
                    return false;
                }
                TrackItem::Reset { .. } if !unseen.contains(&data_stream_id) => {}
                TrackItem::EndOfSubgroup { .. } if !unseen.contains(&data_stream_id) => {
                    let code = ResetStreamErrorCode::CANCELLED;
                    *item = TrackItem::Reset {
                        data_stream_id,
                        code,
                    };
                }
                _ => return false,
            }
            bytes += queued.bytes;
            true
        });
        self.bytes = bytes;
        self.open.retain(|id, _| !streams.contains(id));
        self.ended.retain(|(id, bytes)| {
            let is_kept = !streams.contains(id);
            if !is_kept {
                self.ended_bytes -= bytes;
            }
            is_kept
        });
        before - bytes
    }

    #[cfg(test)]
    fn check(&self) {
        let of_queue = self.queue.iter().map(|queued| queued.bytes);
        assert_eq!(self.bytes, of_queue.sum());
        let of_ended = self.ended.iter().map(|(_, bytes)| bytes);
        assert_eq!(self.ended_bytes, of_ended.sum());
    }

    /// The older half of what has ended.
    fn older_half(&self) -> BTreeSet<DataStreamId> {
        let mut bytes = 0;
        let is_older = |(_, of_stream): &&(DataStreamId, usize)| {
            let is_older = bytes < self.ended_bytes.div_ceil(2);
            bytes += of_stream;
            is_older
        };
        self.ended
            .iter()
            .take_while(is_older)
            .map(|(id, _)| *id)
            .collect()
    }
}

fn item_bytes(item: &ObjectStreamItem) -> usize {
    ITEM_BYTES
        + match item {
            ObjectStreamItem::Object { header, .. } => header.extensions.len(),
            ObjectStreamItem::Payload(payload) => payload.len(),
            _ => 0,
        }
}

impl DataStream {
    pub(super) fn new(
        codec: MoQObjectStreamCodec,
        header: DataHeader,
        data_stream_id: DataStreamId,
    ) -> Self {
        Self {
            codec,
            header,
            data_stream_id,
            is_started: false,
            is_held: false,
            held: VecDeque::new(),
            unread: 0,
            takes: None,
            end: None,
            object: None,
            has_objects: false,
            receivers: Vec::new(),
            bytes: 0,
            paused: false,
            unread_since: None,
        }
    }

    fn alias(&self) -> Option<u64> {
        match &self.header {
            DataHeader::Subgroup(header) => Some(header.track_alias),
            DataHeader::Fetch(_) => None,
        }
    }

    pub(super) fn fetch(&self) -> Option<ExpectedFetch> {
        match &self.header {
            DataHeader::Subgroup(_) => None,
            DataHeader::Fetch(expected) => Some(*expected),
        }
    }
}

impl Request {
    pub(super) fn subscriber(&self) -> Option<&SubscribeTrackReceiveState> {
        match &self.track {
            Track::Subscriber(subscriber) => Some(subscriber),
            Track::Publisher(_) | Track::Fetch(_) | Track::Status | Track::Namespaces(_) => None,
        }
    }

    /// Whether we have to look at each object. If the publisher sends more than
    /// it should for any other reason, that is for the application to see.
    fn has_to_filter(&self) -> bool {
        !self.settings.range_filters.is_empty()
            || self
                .subscriber()
                .is_some_and(|subscriber| subscriber.shares_alias || subscriber.trims)
    }

    fn is_open_for_streams(&self) -> bool {
        self.subscriber()
            .is_some_and(|subscriber| !subscriber.is_final)
    }

    fn takes(&self, header: &ObjectHeader) -> bool {
        if !self.accepted || !self.has_to_filter() {
            return self.accepted;
        }
        let location = AbsoluteLocation::new(header.group, header.id);
        let mut default_priority = self.subscriber().and_then(|state| state.default_priority);
        if self.settings.include_properties {
            default_priority = default_priority.or(Some(DEFAULT_PUBLISHER_PRIORITY));
        }
        let passes = |filters: &RangeFilters| {
            self.settings.has_unknown_filters || filters.may_pass_object(header, default_priority)
        };
        let mut is_selected = self.settings.range.contains(location);
        if is_selected && passes(&self.settings.range_filters) {
            return true;
        }
        // The publisher may have applied any of the updates that we have sent, so an object that
        // only the new filters select is no surprise.
        self.sent_updates.iter().any(|update| {
            is_selected = update.may_select(location).unwrap_or(is_selected);
            is_selected && passes(&update.range_filters)
        })
    }

    /// Whether we would see the last object of a group, if there is one.
    fn takes_last_of(&self, group: u64) -> bool {
        let last = AbsoluteLocation::new(group, u64::MAX);
        // An object that range filters leave out may be the last one.
        self.settings.range_filters.is_empty()
            && (self.settings.range.contains(last)
                || self
                    .sent_updates
                    .iter()
                    .any(|update| update.may_select(last) == Some(true)))
    }
}

impl MoQSession {
    /// We ask for `filter`.
    pub(super) fn note_filter(&mut self, request_id: RequestId, filter: Option<LocationFilter>) {
        let trims = filter.is_some_and(|filter| must_trim(self.context.version(), filter));
        if let Some(subscriber) = self.requests.subscriber(request_id) {
            subscriber.trims |= trims;
        }
    }

    // --- Aliases

    /// Before anything is done with an alias from the peer. `false`: the peer uses the alias for another track, and the session is
    /// closed.
    pub(super) fn check_alias(&mut self, alias: u64, full_track_name: &FullTrackName) -> bool {
        let Some(live) = self.aliases.live.get(&alias) else {
            return true;
        };
        if live.full_track_name == *full_track_name {
            return true;
        }
        // After PUBLISH_DONE, the alias is free again.
        let requests = live.requests.clone();
        let is_ending = |id: &RequestId| self.requests.get(*id).is_some_and(Request::is_ending);
        if !requests.iter().all(is_ending) {
            self.close_with(
                SessionCloseErrorCode::DUPLICATE_TRACK_ALIAS,
                "one alias for two tracks",
            );
            return false;
        }
        for request_id in requests {
            let code = ResetStreamErrorCode::CANCELLED;
            // Only if it had none.
            let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, "");
            self.end_subscription(request_id, code, done);
            self.remove_request(request_id, code);
        }
        true
    }

    /// `release_alias` has to follow when the subscription is accepted.
    pub(super) fn add_alias(&mut self, request_id: RequestId, alias: u64) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let full_track_name = request.full_track_name.clone();
        self.aliases.ended.retain(|(ended, _)| *ended != alias);
        // What has waited for longer is of a track that had the alias before.
        let timeout = self.context.settings().unknown_alias_timeout;
        let now = self.context.now();
        self.held_datagrams
            .retain(alias, |datagram| now < datagram.at + timeout);
        let live = self.aliases.live.entry(alias).or_insert(TrackAlias {
            full_track_name,
            requests: Vec::new(),
        });
        live.requests.push(request_id);
        let sharing = if live.requests.len() > 1 {
            live.requests.clone()
        } else {
            Vec::new()
        };
        if let Some(subscriber) = self.requests.subscriber(request_id) {
            subscriber.track_alias = Some(alias);
        }
        for request_id in sharing {
            if let Some(subscriber) = self.requests.subscriber(request_id) {
                subscriber.shares_alias = true;
            }
        }
        // The streams that were waiting for it belong to this request.
        for stream_id in self.held_streams.clone() {
            if self.is_stream_of(stream_id, alias) {
                self.output.cancel(TimerId::UnknownAlias(stream_id));
                self.count_stream(stream_id, request_id);
            }
        }
        // It may want what the others have paused.
        self.resume_data_streams();
    }

    fn is_stream_of(&self, stream_id: StreamId, alias: u64) -> bool {
        matches!(
            self.peer_streams.get(&stream_id),
            Some(PeerStream::Data(stream)) if stream.alias() == Some(alias)
        )
    }

    /// `false`: the subscription takes no new streams.
    pub(super) fn count_stream(&mut self, stream_id: StreamId, request_id: RequestId) -> bool {
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return false;
        };
        if subscriber.is_final {
            return false;
        }
        if subscriber.open_streams.insert(stream_id) {
            subscriber.streams_received += 1;
        }
        true
    }

    /// Of a subscription or a FETCH.
    pub(super) fn open_data_streams(&self, request_id: RequestId) -> Vec<StreamId> {
        match self.requests.get(request_id).map(|request| &request.track) {
            Some(Track::Subscriber(subscriber)) => {
                subscriber.open_streams.iter().copied().collect()
            }
            Some(Track::Fetch(fetch)) => match fetch.data {
                FetchData::Open(stream_id) => vec![stream_id],
                FetchData::NotBegun | FetchData::Ended => Vec::new(),
            },
            Some(Track::Publisher(_) | Track::Status | Track::Namespaces(_)) | None => Vec::new(),
        }
    }

    /// We do not want this track, so its data can go.
    pub(super) fn end_alias(&mut self, alias: u64) {
        if self.aliases.live.contains_key(&alias) {
            return; // Another subscription to the same track.
        }
        self.aliases.ended.retain(|(ended, _)| *ended != alias);
        self.aliases.ended.push_back((alias, self.context.now()));
        if self.aliases.ended.len() > MAX_ENDED_ALIASES {
            self.aliases.ended.pop_front();
        }
        self.held_datagrams.take(alias);
        for stream_id in self.held_streams.clone() {
            if self.is_stream_of(stream_id, alias) {
                self.stop_data_stream(stream_id, ResetStreamErrorCode::CANCELLED);
            }
        }
    }

    /// Everything that has waited for the alias or for the application.
    pub(super) fn release_alias(&mut self, alias: u64) {
        for datagram in self.held_datagrams.take(alias) {
            self.deliver_datagram(alias, datagram);
        }
        for stream_id in self.held_streams.clone() {
            if self.is_stream_of(stream_id, alias) {
                self.release_stream(stream_id);
            }
        }
    }

    pub(super) fn release_track(&mut self, request_id: RequestId) {
        if let Some(alias) = self
            .requests
            .subscriber(request_id)
            .and_then(|subscriber| subscriber.track_alias)
        {
            self.release_alias(alias);
        }
    }

    fn destination(&self, alias: u64) -> Destination {
        if let Some(live) = self.aliases.live.get(&alias) {
            let is_accepted = |id: &RequestId| {
                self.requests
                    .get(*id)
                    .is_some_and(|request| request.accepted)
            };
            return if live.requests.iter().any(is_accepted) {
                Destination::Deliver
            } else {
                Destination::WaitForAnswer
            };
        }
        // Late data of a track that has ended is not worth waiting for. But the
        // publisher may use the alias again, for a SUBSCRIBE that is under way.
        let has_ended = self.aliases.ended.iter().any(|(ended, at)| {
            let is_recent =
                self.context.now() < *at + self.context.settings().unknown_alias_timeout;
            *ended == alias && is_recent
        });
        let is_unanswered = |request: &Request| {
            request.is_ours && request.request == FrameType::Subscribe && !request.accepted
        };
        if has_ended
            && !self
                .requests
                .iter()
                .any(|(_, request)| is_unanswered(request))
        {
            Destination::Discard
        } else {
            Destination::WaitForAlias
        }
    }

    // --- Streams

    pub(super) fn take_data_stream(&mut self, stream_id: StreamId) -> Option<Box<DataStream>> {
        if !matches!(self.peer_streams.get(&stream_id), Some(PeerStream::Data(_))) {
            return None;
        }
        match self.peer_streams.remove(&stream_id) {
            Some(PeerStream::Data(stream)) => Some(stream),
            _ => None,
        }
    }

    /// New bytes are in the codec.
    pub(super) fn read_data_stream(&mut self, stream_id: StreamId, fin: bool) {
        let Some(mut stream) = self.take_data_stream(stream_id) else {
            return;
        };
        if !stream.is_started && !self.start_data_stream(stream_id, &mut stream) {
            return self.refuse_data_stream(stream_id, fin);
        }
        self.decode_data_stream(stream_id, stream, fin.then_some(StreamEnd::Fin));
    }

    /// The stream is in no map.
    pub(super) fn decode_data_stream(
        &mut self,
        stream_id: StreamId,
        mut stream: Box<DataStream>,
        end: Option<StreamEnd>,
    ) {
        stream.end = stream.end.or(end);
        if stream.is_held && stream.fetch().is_some() {
            self.hold_unread(&mut stream);
            return self.put_back(stream_id, stream);
        }
        loop {
            match stream.codec.poll_item() {
                Ok(Some(item)) => self.on_stream_item(&mut stream, stream_id, item),
                Ok(None) => break,
                Err(error) => {
                    self.peer_streams
                        .insert(stream_id, PeerStream::Data(stream));
                    return self.close_on(error);
                }
            }
        }
        if let Some(StreamEnd::Fin) = stream.end
            && let Err(error) = stream.codec.finish()
        {
            self.peer_streams
                .insert(stream_id, PeerStream::Data(stream));
            return self.close_on(error);
        }
        self.put_back(stream_id, stream);
    }

    pub(super) fn on_data_stream_reset(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        if let Some(mut stream) = self.take_data_stream(stream_id)
            && (stream.is_started || self.start_data_stream(stream_id, &mut stream))
        {
            stream.end = stream.end.or(Some(StreamEnd::Reset(code)));
            self.put_back(stream_id, stream);
        }
    }

    fn put_back(&mut self, stream_id: StreamId, mut stream: Box<DataStream>) {
        let end = stream.end;
        if stream.is_held || end.is_none() {
            self.limit_data_stream(stream_id, &mut stream);
            self.peer_streams
                .insert(stream_id, PeerStream::Data(stream));
            if self.held_streams.len() > MAX_HELD_STREAMS {
                self.give_up_streams(&[self.held_streams[0]]);
            }
        } else if let Some(end) = end {
            self.end_data_stream(stream_id, &stream, end);
        }
    }

    /// `false`: nobody wants it.
    fn start_data_stream(&mut self, stream_id: StreamId, stream: &mut DataStream) -> bool {
        stream.is_started = true;
        let alias = match &stream.header {
            DataHeader::Subgroup(header) => header.track_alias,
            DataHeader::Fetch(expected) => {
                let expected = *expected;
                return self.start_fetch_stream(stream_id, stream, expected);
            }
        };
        let destination = self.destination(alias);
        match destination {
            Destination::Discard => return false,
            Destination::Deliver => {}
            Destination::WaitForAnswer | Destination::WaitForAlias => {
                stream.is_held = true;
                self.held_streams.push(stream_id);
            }
        }
        for request_id in self.requests_of(Some(alias)) {
            self.count_stream(stream_id, request_id);
        }
        if destination == Destination::WaitForAlias {
            let timeout = self.context.settings().unknown_alias_timeout;
            self.arm(TimerId::UnknownAlias(stream_id), timeout);
        }
        if !stream.is_held {
            self.begin_unfiltered(stream, stream_id);
        }
        true
    }

    fn requests_of(&self, alias: Option<u64>) -> Vec<RequestId> {
        let live = alias.and_then(|alias| self.aliases.live.get(&alias));
        live.map(|live| live.requests.clone()).unwrap_or_default()
    }

    /// Without a filter, even an empty subgroup is of interest.
    fn begin_unfiltered(&mut self, stream: &mut DataStream, stream_id: StreamId) {
        for request_id in self.requests_of(stream.alias()) {
            if let Some(request) = self.requests.get(request_id)
                && request.accepted
                && !request.has_to_filter()
                && request.is_open_for_streams()
            {
                self.begin_receiver(stream, stream_id, request_id, None);
            }
        }
    }

    /// `subgroup`: its ID, if an object has told us.
    fn begin_receiver(
        &mut self,
        stream: &mut DataStream,
        stream_id: StreamId,
        request_id: RequestId,
        subgroup: Option<u64>,
    ) {
        // It may have joined the alias when the stream was open already.
        self.count_stream(stream_id, request_id);
        let DataHeader::Subgroup(header) = &stream.header else {
            return;
        };
        let group = header.group;
        let mut options: BeginSubgroupOptions = header.options;
        let mut format = header.subgroup;
        if stream.has_objects {
            // This subscription does not get the first object.
            options.begins_with_first_object = false;
            if let (SubgroupIdFormat::FirstObject, Some(subgroup)) = (format, subgroup) {
                format = SubgroupIdFormat::Present(subgroup);
            }
        }
        if let Some(request) = self.requests.get(request_id)
            && request.has_to_filter()
            && !request.takes_last_of(group)
        {
            options.contains_last_in_group = false; // Maybe, but not for this one.
        }
        let item = TrackItem::BeginSubgroup {
            data_stream_id: stream.data_stream_id,
            group,
            subgroup: format,
            priority: header.priority,
            options,
        };
        stream.receivers.push(Receiver {
            request_id,
            takes_object: false,
        });
        self.deliver(Some((stream_id, stream)), request_id, item);
        self.stats(
            request_id,
            MoQStatsEvent::SubscriptionStreamOpened {
                data_stream_id: stream.data_stream_id,
            },
        );
    }

    /// From the codec: adds the time.
    fn on_stream_item(
        &mut self,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
    ) {
        let now = self.context.now();
        match item {
            ObjectStreamItem::Object { header, length }
                if length > 0 && object_starts_with_payload(self.context.version()) =>
            {
                stream.object = Some((header, length));
            }
            item => {
                if let Some((header, length)) = stream.object.take() {
                    let object = ObjectStreamItem::Object { header, length };
                    self.hold_or_deliver(stream, stream_id, object, now);
                }
                self.hold_or_deliver(stream, stream_id, item, now);
            }
        }
    }

    fn hold_or_deliver(
        &mut self,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        if stream.is_held {
            let bytes = item_bytes(&item);
            stream.bytes += bytes;
            self.received_bytes += bytes;
            self.output.set_unread(self.received_bytes);
            stream.held.push_back((item, at));
        } else {
            self.deliver_stream_item(stream, stream_id, item, at);
        }
    }

    fn deliver_stream_item(
        &mut self,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        if stream.fetch().is_some() {
            return self.deliver_fetch_item(stream, stream_id, item, at);
        }
        let data_stream_id = stream.data_stream_id;
        match item {
            ObjectStreamItem::Object { header, length } => {
                for request_id in self.requests_of(stream.alias()) {
                    let is_receiver = |r: &Receiver| r.request_id == request_id;
                    let has_begun = stream.receivers.iter().any(is_receiver);
                    let takes_object = self.requests.get(request_id).is_some_and(|request| {
                        request.takes(&header) && (has_begun || request.is_open_for_streams())
                    });
                    if takes_object && !has_begun {
                        self.begin_receiver(stream, stream_id, request_id, header.subgroup);
                    }
                    if let Some(receiver) = stream
                        .receivers
                        .iter_mut()
                        .find(|receiver| receiver.request_id == request_id)
                    {
                        receiver.takes_object = takes_object;
                    }
                    if takes_object {
                        let item = TrackItem::BeginObject {
                            data_stream_id,
                            header: header.clone(),
                            length,
                            at,
                        };
                        self.deliver(Some((stream_id, stream)), request_id, item);
                    }
                }
                stream.has_objects = true;
            }
            ObjectStreamItem::Payload(payload) => {
                for index in 0..stream.receivers.len() {
                    let receiver = &stream.receivers[index];
                    if receiver.takes_object {
                        let item = TrackItem::ObjectPayload {
                            data_stream_id,
                            payload: payload.clone(),
                        };
                        let request_id = receiver.request_id;
                        self.deliver(Some((stream_id, stream)), request_id, item);
                    }
                }
            }
            // The header is through, and the others are only in a FETCH.
            ObjectStreamItem::Header(_) | ObjectStreamItem::EndOfRange { .. } => {}
        }
    }

    /// The stream is in no map any more.
    fn end_data_stream(&mut self, stream_id: StreamId, stream: &DataStream, end: StreamEnd) {
        self.paused_streams.remove(&stream_id);
        self.set_unread(stream_id, stream.unread_since, None);
        let data_stream_id = stream.data_stream_id;
        let fetch = stream.fetch();
        for receiver in &stream.receivers {
            let item = match end {
                StreamEnd::Fin if fetch.is_some() => TrackItem::EndOfFetch { data_stream_id },
                StreamEnd::Fin => TrackItem::EndOfSubgroup { data_stream_id },
                StreamEnd::Reset(code) => TrackItem::Reset {
                    data_stream_id,
                    code,
                },
            };
            self.deliver(None, receiver.request_id, item);
            self.stats(
                receiver.request_id,
                match fetch {
                    Some(_) => MoQStatsEvent::FetchEnd,
                    None => MoQStatsEvent::SubscriptionStreamClosed { data_stream_id },
                },
            );
        }
        self.limit_ended_streams();
        if let Some(fetch) = fetch {
            return self.on_fetch_stream_ended(stream_id, fetch);
        }
        for request_id in self.requests_of(stream.alias()) {
            if let Some(subscriber) = self.requests.subscriber(request_id) {
                subscriber.open_streams.remove(&stream_id);
            }
            self.check_publish_done(request_id);
        }
    }

    fn release_stream(&mut self, stream_id: StreamId) {
        self.held_streams.retain(|held| *held != stream_id);
        let Some(mut stream) = self.take_data_stream(stream_id) else {
            return;
        };
        stream.is_held = false;
        self.begin_unfiltered(&mut stream, stream_id);
        for (item, at) in std::mem::take(&mut stream.held) {
            let bytes = item_bytes(&item);
            stream.bytes -= bytes;
            self.received_bytes -= bytes;
            self.output.set_unread(self.received_bytes);
            self.deliver_stream_item(&mut stream, stream_id, item, at);
        }
        self.put_back(stream_id, stream);
    }

    pub(super) fn on_unknown_alias_timeout(&mut self, stream_id: StreamId) {
        self.stop_data_stream(stream_id, ResetStreamErrorCode::CANCELLED);
    }

    /// Nobody wants it any more.
    pub(super) fn stop_data_stream(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        self.held_streams.retain(|held| *held != stream_id);
        self.paused_streams.remove(&stream_id);
        self.output.cancel(TimerId::UnknownAlias(stream_id));
        let Some(stream) = self.take_data_stream(stream_id) else {
            return;
        };
        self.set_unread(stream_id, stream.unread_since, None);
        let held = stream.held.iter().map(|(item, _)| item_bytes(item));
        self.received_bytes -= held.sum::<usize>() + stream.unread;
        self.output.set_unread(self.received_bytes);
        if stream.end.is_none() {
            self.act(TransportAction::StopSending { stream_id, code });
        }
    }

    /// At the end of the session.
    pub(super) fn drop_held_streams(&mut self) {
        for stream_id in self.held_streams.clone() {
            self.stop_data_stream(stream_id, ResetStreamErrorCode::SESSION_CLOSED);
        }
    }

    #[cfg(test)]
    pub(super) fn check_received_bytes(&self) {
        let waiting = |stream: &DataStream| {
            stream.unread
                + stream
                    .held
                    .iter()
                    .map(|(item, _)| item_bytes(item))
                    .sum::<usize>()
        };
        let mut total = 0;
        let mut of_streams: BTreeMap<StreamId, usize> = BTreeMap::new();
        for (stream_id, stream) in &self.peer_streams {
            if let PeerStream::Data(stream) = stream {
                total += waiting(stream);
                of_streams.insert(*stream_id, waiting(stream));
                assert_eq!(stream.paused, self.paused_streams.contains(stream_id));
                if let Some(since) = stream.unread_since {
                    assert!(self.unread_streams.contains(&(since, *stream_id)));
                }
            }
        }
        for paused in self.paused_requests.values() {
            paused.check();
        }
        let paused = self.paused_requests.values().flat_map(|it| &it.queue);
        for queued in self.data.iter().chain(paused) {
            total += queued.bytes;
            let stream = queued.stream_id.and_then(|id| of_streams.get_mut(&id));
            if let Some(bytes) = stream {
                *bytes += queued.bytes;
            }
        }
        assert_eq!(self.received_bytes, total);
        for (stream_id, bytes) in of_streams {
            let Some(PeerStream::Data(stream)) = self.peer_streams.get(&stream_id) else {
                unreachable!();
            };
            assert_eq!(stream.bytes, bytes, "{stream_id:?}");
        }
        let datagrams = self.held_datagrams.aliases.iter().flat_map(|(_, all)| all);
        let bytes: usize = datagrams.map(HeldDatagram::bytes).sum();
        assert_eq!(self.held_datagrams.bytes, bytes);
    }

    // --- Datagrams

    pub(super) fn on_object_datagram(
        &mut self,
        alias: u64,
        header: ObjectHeader,
        last_in_group: bool,
        payload: Bytes,
    ) {
        let datagram = HeldDatagram {
            header,
            payload,
            last_in_group,
            at: self.context.now(),
        };
        match self.destination(alias) {
            Destination::Deliver => self.deliver_datagram(alias, datagram),
            Destination::WaitForAnswer | Destination::WaitForAlias => {
                if !self.held_datagrams.push(alias, datagram) {
                    self.drop_datagram(alias);
                }
            }
            Destination::Discard => {}
        }
    }

    fn drop_datagram(&mut self, alias: u64) {
        for request_id in self.requests_of(Some(alias)) {
            self.stats(request_id, MoQStatsEvent::DatagramDropped);
        }
    }

    fn deliver_datagram(&mut self, alias: u64, datagram: HeldDatagram) {
        // Nobody can hold the sender back, so the rest gets lost.
        let limits = self.context.settings().buffering_thresholds;
        if self.received_bytes >= limits.per_session_receive {
            return self.drop_datagram(alias);
        }
        let HeldDatagram {
            header,
            payload,
            last_in_group,
            at,
        } = datagram;
        for request_id in self.requests_of(Some(alias)) {
            let request = self.requests.get(request_id);
            if request.is_some_and(|request| request.takes(&header)) {
                let paused = self.paused_requests.get(&request_id);
                if paused.is_some_and(|paused| paused.bytes >= limits.per_stream_receive) {
                    // It must not take the room of the others.
                    self.stats(request_id, MoQStatsEvent::DatagramDropped);
                    continue;
                }
                let item = TrackItem::Datagram {
                    header: header.clone(),
                    payload: payload.clone(),
                    last_in_group,
                    at,
                };
                self.deliver(None, request_id, item);
            }
        }
    }

    // --- To the application

    /// `stream`: the one that it counts for, if it is still open.
    pub(super) fn deliver(
        &mut self,
        stream: Option<(StreamId, &mut DataStream)>,
        request_id: RequestId,
        item: TrackItem,
    ) {
        let bytes = item.buffered_size();
        let stream_id = stream.map(|(stream_id, stream)| {
            stream.bytes += bytes;
            stream_id
        });
        self.received_bytes += bytes;
        self.output.set_unread(self.received_bytes);
        let queued = QueuedData {
            data: Timed::new(self.context.now(), TrackData::new(request_id, item)),
            stream_id,
            bytes,
        };
        if let Some(paused) = self.paused_requests.get_mut(&request_id) {
            paused.push(queued);
        } else {
            self.data.push_back(queued);
        }
        self.note_received();
    }

    /// Reports when the session is full, and when it is half empty again.
    fn note_received(&mut self) {
        let limit = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_receive;
        let is_full = if self.receive_is_full {
            self.received_bytes > limit / 2
        } else {
            self.received_bytes >= limit
        };
        if std::mem::replace(&mut self.receive_is_full, is_full) != is_full {
            self.emit_buffered();
        }
    }

    pub(super) fn deliver_publish_done(&mut self, request_id: RequestId, done: PublishDone) {
        self.deliver(None, request_id, TrackItem::PublishDone(done));
    }

    pub(super) fn next_data(&mut self) -> Option<Timed<TrackData>> {
        let queued = self.data.pop_front()?;
        let half = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_receive
            / 2;
        let was_over_half = self.received_bytes > half;
        self.on_data_taken(queued.stream_id, queued.bytes);
        if !self.output.is_closed() && !self.paused_streams.is_empty() {
            // There may be many of them, so only when it matters to all.
            if was_over_half && self.received_bytes <= half {
                self.resume_data_streams();
            } else if let Some(stream_id) = queued.stream_id {
                self.resume_data_stream(stream_id);
            }
        }
        Some(queued.data)
    }

    fn on_data_taken(&mut self, stream_id: Option<StreamId>, bytes: usize) {
        self.received_bytes -= bytes;
        self.output.set_unread(self.received_bytes);
        if let Some(stream_id) = stream_id
            && let Some(PeerStream::Data(stream)) = self.peer_streams.get_mut(&stream_id)
        {
            stream.bytes -= bytes;
        }
        self.note_received();
    }

    // --- Flow control by the application

    /// Whether the application takes the data of this subscription. It may pause
    /// one that has ended, as long as it has not read the end.
    pub(super) fn flow_control(
        &mut self,
        request_id: RequestId,
        state: FlowControlState,
    ) -> Result<(), Error> {
        let is_paused = self.paused_requests.contains_key(&request_id);
        match self.requests.get(request_id) {
            Some(request) if request.is_publisher() => {
                return Err(api_error("we publish this track, so no data comes in"));
            }
            Some(request) if matches!(request.track, Track::Namespaces(_)) => {
                return Err(api_error("a request about namespaces has no data"));
            }
            None if !is_paused => {
                self.check_open(request_id)?;
                return Err(api_error("an update has no data"));
            }
            _ => {}
        }
        match state {
            FlowControlState::Blocked if !is_paused => self.pause_request(request_id),
            FlowControlState::Unblocked if is_paused => {
                self.resume_request(request_id);
                self.resume_data_streams();
            }
            FlowControlState::Blocked | FlowControlState::Unblocked => {}
        }
        Ok(())
    }

    /// What is here already waits too.
    fn pause_request(&mut self, request_id: RequestId) {
        let mut paused = PausedData::default();
        for queued in std::mem::take(&mut self.data) {
            if queued.data.message.request_id == request_id {
                paused.push(queued);
            } else {
                self.data.push_back(queued);
            }
        }
        self.paused_requests.insert(request_id, paused);
        for stream_id in self.open_data_streams(request_id) {
            if let Some(mut stream) = self.take_data_stream(stream_id) {
                self.limit_data_stream(stream_id, &mut stream);
                self.peer_streams
                    .insert(stream_id, PeerStream::Data(stream));
            }
        }
    }

    fn resume_request(&mut self, request_id: RequestId) {
        let paused = self.paused_requests.remove(&request_id);
        for mut queued in paused.unwrap_or_default().queue {
            // Times never go back. When an object arrived is in the object.
            queued.data.now = self.context.now();
            self.data.push_back(queued);
        }
    }

    /// At the end of the session: the application has to see how all of them end.
    pub(super) fn resume_all_requests(&mut self) {
        while let Some((&request_id, _)) = self.paused_requests.first_key_value() {
            self.resume_request(request_id);
        }
    }

    /// Nobody takes what this stream brings.
    fn is_paused_by_application(&self, stream: &DataStream) -> bool {
        if let Some(fetch) = stream.fetch() {
            return self.paused_requests.contains_key(&fetch.receiver);
        }
        let live = stream
            .alias()
            .and_then(|alias| self.aliases.live.get(&alias));
        !self.paused_requests.is_empty()
            && live.is_some_and(|live| {
                let is_paused = |id| self.paused_requests.contains_key(id);
                live.requests.iter().all(is_paused)
            })
    }

    /// The application has cancelled the request.
    pub(super) fn discard_data(&mut self, request_id: RequestId) {
        self.resume_request(request_id);
        let queue = std::mem::take(&mut self.data);
        for queued in queue {
            if queued.data.message.request_id == request_id {
                self.on_data_taken(queued.stream_id, queued.bytes);
            } else {
                self.data.push_back(queued);
            }
        }
        self.resume_data_streams();
    }

    /// Stops reading a stream that has too much waiting, or that makes all of
    /// them have too much. One with nothing waiting may always read, so there is
    /// no deadlock.
    fn limit_data_stream(&mut self, stream_id: StreamId, stream: &mut DataStream) {
        self.check_unread(stream_id, stream);
        let limits = self.context.settings().buffering_thresholds;
        let is_full = stream.bytes > 0
            && (stream.bytes >= limits.per_stream_receive
                || self.received_bytes >= limits.per_session_receive);
        if !stream.paused
            && stream.end.is_none()
            && (is_full || self.is_paused_by_application(stream))
        {
            stream.paused = true;
            self.paused_streams.insert(stream_id);
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: false,
            });
        }
    }

    /// At half the limit, so that it does not go back and forth.
    pub(super) fn resume_data_streams(&mut self) {
        for stream_id in self.paused_streams.clone() {
            self.resume_data_stream(stream_id);
        }
    }

    fn resume_data_stream(&mut self, stream_id: StreamId) {
        if !self.paused_streams.contains(&stream_id) {
            return;
        }
        let Some(mut stream) = self.take_data_stream(stream_id) else {
            self.paused_streams.remove(&stream_id);
            return;
        };
        self.check_unread(stream_id, &mut stream);
        let limits = self.context.settings().buffering_thresholds;
        let has_room = self.received_bytes <= limits.per_session_receive / 2
            && stream.bytes <= limits.per_stream_receive / 2;
        if (stream.bytes == 0 || has_room) && !self.is_paused_by_application(&stream) {
            stream.paused = false;
            self.paused_streams.remove(&stream_id);
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: true,
            });
        }
        self.peer_streams
            .insert(stream_id, PeerStream::Data(stream));
    }

    // --- Data that nobody reads

    /// A FETCH has only one stream, and it is not the publisher who decides how many there are.
    fn check_unread(&mut self, stream_id: StreamId, stream: &mut DataStream) {
        let is_unread = stream.end.is_none()
            && stream.fetch().is_none()
            && (stream.is_held || self.is_paused_by_application(stream));
        if stream.unread_since.is_some() != is_unread {
            let since = is_unread.then_some(self.context.now());
            self.set_unread(stream_id, stream.unread_since, since);
            stream.unread_since = since;
        }
    }

    fn set_unread(&mut self, stream_id: StreamId, old: Option<Instant>, new: Option<Instant>) {
        if let Some(since) = old {
            self.unread_streams.remove(&(since, stream_id));
        }
        if let Some(since) = new {
            self.unread_streams.insert((since, stream_id));
        }
        if old != new {
            self.arm_unread_streams();
        }
    }

    fn arm_unread_streams(&mut self) {
        if self.output.is_closed() {
            return;
        }
        let is_over = self.unread_streams.len() > self.context.settings().max_unread_streams;
        let oldest = self.unread_streams.first().filter(|_| is_over);
        let at = oldest
            .map(|(since, _)| since.checked_add(self.context.settings().unread_stream_timeout));
        match at {
            Some(at) => self.output.arm_at(TimerId::UnreadStreams, at),
            None => self.output.cancel(TimerId::UnreadStreams),
        }
    }

    /// There are too many, and some have waited for too long.
    pub(super) fn give_up_unread_streams(&mut self) {
        let settings = *self.context.settings();
        let count = self
            .unread_streams
            .len()
            .saturating_sub(settings.max_unread_streams);
        let is_late = |since: Instant| {
            self.context.now().saturating_duration_since(since) >= settings.unread_stream_timeout
        };
        let oldest = self.unread_streams.iter().take(count);
        let oldest = oldest.take_while(|(since, _)| is_late(*since));
        let streams: Vec<_> = oldest.map(|(_, stream_id)| *stream_id).collect();
        self.give_up_streams(&streams);
        self.arm_unread_streams();
    }

    /// The peer can stop sending them, and open others. For the application, it is as if they had
    /// never come, or as if the peer had reset them.
    fn give_up_streams(&mut self, streams: &[StreamId]) {
        let code = ResetStreamErrorCode::CANCELLED;
        let mut given_up: BTreeMap<RequestId, BTreeSet<DataStreamId>> = BTreeMap::new();
        let mut requests = BTreeSet::new();
        for stream_id in streams {
            let Some(PeerStream::Data(stream)) = self.peer_streams.get_mut(stream_id) else {
                continue;
            };
            let data_stream_id = stream.data_stream_id;
            let alias = stream.alias();
            let receivers = std::mem::take(&mut stream.receivers);
            requests.extend(self.requests_of(alias));
            for Receiver { request_id, .. } in receivers {
                given_up
                    .entry(request_id)
                    .or_default()
                    .insert(data_stream_id);
                // If the application does not know the stream, this goes as well.
                let item = TrackItem::Reset {
                    data_stream_id,
                    code,
                };
                self.deliver(None, request_id, item);
                self.stats(
                    request_id,
                    MoQStatsEvent::SubgroupReset {
                        data_stream_id,
                        code,
                    },
                );
            }
            self.stop_data_stream(*stream_id, code);
        }
        for (request_id, streams) in given_up {
            self.forget_data(request_id, &streams);
        }
        for request_id in requests {
            if let Some(subscriber) = self.requests.subscriber(request_id) {
                for stream_id in streams {
                    subscriber.open_streams.remove(stream_id);
                }
            }
            self.check_publish_done(request_id);
        }
    }

    fn forget_data(&mut self, request_id: RequestId, streams: &BTreeSet<DataStreamId>) {
        if let Some(paused) = self.paused_requests.get_mut(&request_id) {
            self.received_bytes -= paused.give_up(streams);
            self.output.set_unread(self.received_bytes);
            self.note_received();
        }
    }

    /// Nobody can hold back a stream that has ended, but the application may have paused its
    /// request. If the session is full, and a good part of that is such data, the older half of it
    /// goes, for the request that has the most.
    fn limit_ended_streams(&mut self) {
        let limit = self
            .context
            .settings()
            .buffering_thresholds
            .per_session_receive;
        while self.received_bytes >= limit {
            let ended = |paused: &PausedData| paused.ended_bytes;
            let bytes: usize = self.paused_requests.values().map(ended).sum();
            let most = self.paused_requests.iter().max_by_key(|(_, it)| ended(it));
            let Some((&request_id, paused)) = most.filter(|_| bytes >= limit / 4) else {
                return;
            };
            let streams = paused.older_half();
            if streams.is_empty() {
                return;
            }
            for data_stream_id in &streams {
                let data_stream_id = *data_stream_id;
                let code = ResetStreamErrorCode::CANCELLED;
                self.stats(
                    request_id,
                    MoQStatsEvent::SubgroupReset {
                        data_stream_id,
                        code,
                    },
                );
            }
            self.forget_data(request_id, &streams);
        }
    }

    // --- The end of a subscription

    /// An accepted subscription ends without PUBLISH_DONE, or without the data
    /// that belongs to it. The streams end first.
    pub(super) fn end_subscription(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
        publish_done: PublishDone,
    ) {
        self.reset_receivers(request_id, code);
        let real = self
            .requests
            .subscriber(request_id)
            .and_then(|subscriber| subscriber.publish_done.take());
        self.deliver_publish_done(request_id, real.unwrap_or(publish_done));
    }

    fn reset_receivers(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        for stream_id in self.open_data_streams(request_id) {
            self.reset_receiver(stream_id, request_id, code);
        }
    }

    /// Part of `remove_request`. Streams that nobody else wants are stopped.
    pub(super) fn stop_receiving(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        self.output
            .cancel(TimerId::PublishDoneStreamCount(request_id));
        self.forget_expected_fetches(request_id);
        // Those of a FETCH and of fills belong to nobody else.
        for stream_id in self.open_data_streams(request_id) {
            if let Some(PeerStream::Data(stream)) = self.peer_streams.get(&stream_id)
                && stream.fetch().is_some()
            {
                self.stop_data_stream(stream_id, code);
            }
        }
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        let open_streams = std::mem::take(&mut subscriber.open_streams);
        for fetch_id in std::mem::take(&mut subscriber.fill_fetches) {
            self.abandon_request(fetch_id, code);
        }
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        let Some(alias) = subscriber.track_alias.take() else {
            return;
        };
        let Some(live) = self.aliases.live.get_mut(&alias) else {
            return;
        };
        live.requests.retain(|other| *other != request_id);
        if !live.requests.is_empty() {
            for stream_id in open_streams {
                if let Some(PeerStream::Data(stream)) = self.peer_streams.get_mut(&stream_id) {
                    stream.receivers.retain(|r| r.request_id != request_id);
                }
            }
            return;
        }
        for stream_id in open_streams {
            self.stop_data_stream(stream_id, code);
        }
        self.aliases.live.remove(&alias);
        self.end_alias(alias);
    }
}
