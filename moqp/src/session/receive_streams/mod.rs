//! The data that we get: track aliases, subgroup streams, FETCHes, fills and datagrams.
//!
//! The header of a stream only has a Track Alias (3.1.3). Several subscriptions
//! to one track may share it. Each object then goes to those whose filters
//! select it, and PUBLISH_DONE cannot count the streams of one of them. If the
//! application pauses one of them, a stream goes on for the others until it
//! reaches its limit.
//!
//! Streams of a paused subscription stay open, and the peer can only open so many. So that the
//! other tracks can go on, the oldest ones are given up if there are too many for too long.
//!
//! Many methods return [`Ended`]: the end of a request may have waited for that.

mod data_queues;
mod data_stream;
mod expected_fetch;
mod held_datagrams;
mod queue;
mod tracks;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use bytes::Bytes;

use self::data_queues::DataQueues;
pub(super) use self::data_stream::DataHeader;
use self::data_stream::DataStream;
use self::expected_fetch::FetchKind;
pub(super) use self::expected_fetch::{ExpectedFetch, FetchData};
use self::held_datagrams::{HeldDatagram, HeldDatagrams};
#[cfg(test)]
pub(crate) use self::held_datagrams::{
    MAX_HELD_DATAGRAM_ALIASES, MAX_HELD_DATAGRAM_BYTES, MAX_HELD_DATAGRAMS,
};
use self::tracks::{Destination, ReceivedTrack, TrackAliases};
pub(super) use self::tracks::{Selection, TrackState};
use super::context::Context;
use super::output::Output;
use crate::RequestId;
use crate::code::ResetStreamErrorCode;
use crate::filter::to_fetch_range;
use crate::object::{ObjectHeader, TrackItem};
use crate::property::TrackProperties;
use crate::settings::BufferingThresholds;
use crate::stats::MoQStatsEvent;
use crate::timers::TimerId;
use crate::track::{AbsoluteLocation, FullTrackName};
use crate::transport::StreamId;

/// Streams with data that nobody can take yet, whether they have ended or not. `BufferingThresholds`
/// is for their bytes, but one that has ended cannot be held back.
pub(crate) const MAX_HELD_STREAMS: usize = 1024;

#[derive(Debug)]
pub(super) struct ReceiveStreams {
    /// Our subscriptions.
    tracks: BTreeMap<RequestId, ReceivedTrack>,
    /// Our FETCHes.
    fetches: BTreeMap<RequestId, FetchData>,
    /// By the Request ID in their FETCH_HEADER.
    expected_fetches: HashMap<u64, ExpectedFetch>,
    aliases: TrackAliases,

    streams: HashMap<StreamId, Box<DataStream>>,
    next_data_stream_id: u64,
    /// Nobody can take their data yet. In the order in which they came.
    held_streams: Vec<StreamId>,
    held_datagrams: HeldDatagrams,

    /// What waits for the application, also of requests that have ended.
    queues: DataQueues,
    /// Not taken by the application yet.
    received_bytes: usize,
    /// Objects on open streams that have only begun.
    undecoded_bytes: usize,
    /// `Event::Buffered` has said so.
    is_full_of_undecoded: bool,
    /// `Event::Buffered` has said so.
    is_full: bool,
    /// We stopped reading them.
    paused_streams: BTreeSet<StreamId>,
    /// Something has come on one of them, so the connection has ended.
    is_at_end: bool,
    /// Open streams with data that nobody takes now, and since when.
    unread_streams: BTreeSet<(Instant, StreamId)>,
    /// When the last data came, on a stream or in a datagram.
    last_data: Instant,
}

/// A stream is over, and its last item is on its way to the application. The end of this request
/// may have waited for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
    Subscription(RequestId),
    Fetch(RequestId),
    /// `fetch_id`: the FETCH that stands in for the fill, or the subscription itself.
    Fill {
        fetch_id: RequestId,
        subscription: RequestId,
    },
}

impl ReceiveStreams {
    pub(super) fn new(now: Instant, limits: &BufferingThresholds) -> Self {
        Self {
            tracks: BTreeMap::new(),
            fetches: BTreeMap::new(),
            expected_fetches: HashMap::new(),
            aliases: TrackAliases::default(),
            streams: HashMap::new(),
            next_data_stream_id: 0,
            held_streams: Vec::new(),
            held_datagrams: HeldDatagrams::default(),
            queues: DataQueues::new(limits.per_request_receive),
            received_bytes: 0,
            undecoded_bytes: 0,
            is_full_of_undecoded: false,
            is_full: false,
            paused_streams: BTreeSet::new(),
            is_at_end: false,
            unread_streams: BTreeSet::new(),
            last_data: now,
        }
    }

    // --- Subscriptions

    pub(super) fn add_track(&mut self, request_id: RequestId, selection: Selection) {
        let track = ReceivedTrack::new(selection);
        self.tracks.insert(request_id, track);
    }

    /// Has to follow each change of what the subscription wants.
    pub(super) fn set_selection(&mut self, request_id: RequestId, selection: Selection) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.selection = selection;
        }
    }

    #[cfg(test)]
    pub(super) fn selection(&self, request_id: RequestId) -> Option<&Selection> {
        let track = self.tracks.get(&request_id);
        track.map(|track| &track.selection)
    }

    /// The peer sends more than we ask for, so the rest has to go here.
    pub(super) fn trim(&mut self, request_id: RequestId) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.trims = true;
        }
    }

    pub(super) fn set_properties(&mut self, request_id: RequestId, properties: &TrackProperties) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.default_group_order = properties.default_publisher_group_order;
            track.default_priority = properties.default_publisher_priority;
        }
    }

    /// PUBLISH_DONE is there. `None`: the publisher does not know how many there were.
    pub(super) fn set_stream_count(&mut self, request_id: RequestId, stream_count: Option<u64>) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.stream_count = stream_count;
        }
    }

    /// Streams that have not begun will not come.
    pub(super) fn set_final(&mut self, request_id: RequestId) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.is_final = true;
        }
    }

    /// Whether some have to come that have not begun, as far as PUBLISH_DONE has counted them.
    pub(super) fn misses_streams(&self, request_id: RequestId) -> bool {
        let track = self.tracks.get(&request_id);
        track.is_some_and(|track| {
            let misses_some = |count| track.streams_received < count;
            track.stream_count.is_some_and(misses_some)
        })
    }

    /// Whether every stream that PUBLISH_DONE counted has come and gone. With a
    /// shared alias, nobody can tell which ones it counted.
    pub(super) fn has_all_streams(&self, request_id: RequestId) -> bool {
        let track = self.tracks.get(&request_id);
        track.is_some_and(|track| {
            let has_all = |count| track.streams_received >= count;
            let is_counted = !track.shares_alias && track.stream_count.is_some_and(has_all);
            track.open_streams.is_empty() && (track.is_final || is_counted)
        })
    }

    /// `false`: the subscription takes no new streams.
    fn count_stream(&mut self, stream_id: StreamId, request_id: RequestId) -> bool {
        let track = self.tracks.get_mut(&request_id);
        let Some(track) = track.filter(|track| !track.is_final) else {
            return false;
        };
        if track.open_streams.insert(stream_id) {
            track.streams_received += 1;
        }
        true
    }

    /// Of a subscription or a FETCH.
    fn open_streams(&self, request_id: RequestId) -> Vec<StreamId> {
        if let Some(track) = self.tracks.get(&request_id) {
            return track.open_streams.iter().copied().collect();
        }
        match self.fetches.get(&request_id) {
            Some(FetchData::Open(stream_id)) => vec![*stream_id],
            Some(FetchData::NotBegun | FetchData::Ended) | None => Vec::new(),
        }
    }

    // --- FETCHes

    pub(super) fn add_fetch(&mut self, request_id: RequestId) {
        self.fetches.insert(request_id, FetchData::NotBegun);
    }

    pub(super) fn fetch(&self, request_id: RequestId) -> Option<FetchData> {
        self.fetches.get(&request_id).copied()
    }

    /// Nothing more is missing. Returns how far it was.
    pub(super) fn end_fetch(&mut self, request_id: RequestId) -> Option<FetchData> {
        let data = self.fetches.get_mut(&request_id)?;
        Some(std::mem::replace(data, FetchData::Ended))
    }

    /// The subscription does not wait for the end of this one any more.
    pub(super) fn forget_stream(&mut self, request_id: RequestId, stream_id: StreamId) {
        if let Some(track) = self.tracks.get_mut(&request_id) {
            track.open_streams.remove(&stream_id);
        }
    }

    pub(super) fn expect_fetch(&mut self, wire_id: u64, expected: ExpectedFetch) {
        self.expected_fetches.insert(wire_id, expected);
    }

    /// Its stream is here. `None`: the request has ended, or has its stream.
    pub(super) fn take_expected_fetch(&mut self, wire_id: u64) -> Option<ExpectedFetch> {
        self.expected_fetches.remove(&wire_id)
    }

    /// The publisher opens no stream if there is nothing to fill (3.4).
    pub(super) fn forget_empty_fill(
        &mut self,
        request_id: RequestId,
        update: Option<RequestId>,
        largest: Option<AbsoluteLocation>,
    ) {
        let Some(track) = self.tracks.get(&request_id) else {
            return;
        };
        let filter = track.selection.settings.filter;
        self.expected_fetches.retain(|_, expected| {
            let is_this = expected.owner == request_id
                && expected.kind == FetchKind::Fill { update }
                && largest.is_some();
            !is_this || to_fetch_range(expected.filter.unwrap_or(filter), largest).is_some()
        });
    }

    // --- The end of a request

    /// Nothing more may come for it. Streams of a FETCH and of fills belong to nobody else, so they
    /// are stopped. `remove_request` has to follow.
    pub(super) fn stop_fetches(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        self.expected_fetches
            .retain(|_, expected| expected.owner != request_id && expected.receiver != request_id);
        for stream_id in self.open_streams(request_id) {
            let stream = self.streams.get(&stream_id);
            if stream.is_some_and(|stream| stream.fetch().is_some()) {
                self.stop_data_stream(context, output, stream_id, code);
            }
        }
    }

    /// Streams that nobody else wants are stopped. What is here already can still be read.
    pub(super) fn remove_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        self.queues.on_request_ended(request_id);
        self.fetches.remove(&request_id);
        let Some(track) = self.tracks.remove(&request_id) else {
            return;
        };
        let Some(alias) = track.alias else {
            return;
        };
        if self.aliases.remove(alias, request_id) {
            // Also those that came when it took no more.
            let mut streams = track.open_streams;
            for (stream_id, stream) in &self.streams {
                if stream.alias() == Some(alias) {
                    streams.insert(*stream_id);
                }
            }
            for stream_id in streams {
                self.stop_data_stream(context, output, stream_id, code);
            }
            self.end_alias(context, output, alias);
        } else {
            for stream_id in track.open_streams {
                if let Some(stream) = self.streams.get_mut(&stream_id) {
                    stream.receivers.retain(|r| r.request_id != request_id);
                }
            }
        }
    }

    // --- Aliases

    /// Those that have the alias for another track.
    pub(super) fn other_users(
        &self,
        alias: u64,
        full_track_name: &FullTrackName,
    ) -> Vec<RequestId> {
        let live = self.aliases.get(alias);
        let live = live.filter(|live| live.full_track_name != *full_track_name);
        live.map_or_else(Vec::new, |live| live.requests.clone())
    }

    /// What waits for the alias has to be released when the subscription is accepted.
    pub(super) fn add_alias(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        full_track_name: FullTrackName,
        alias: u64,
    ) {
        let Some(track) = self.tracks.get_mut(&request_id) else {
            return;
        };
        track.alias = Some(alias);
        // What has waited for longer is of a track that had the alias before.
        let timeout = context.settings().unknown_alias_timeout;
        self.held_datagrams
            .retain(alias, |datagram| context.is_within(timeout, datagram.at));
        let sharing = self.aliases.add(alias, full_track_name, request_id);
        if sharing.len() > 1 {
            for request_id in sharing {
                if let Some(track) = self.tracks.get_mut(request_id) {
                    track.shares_alias = true;
                }
            }
        }
        // The streams that were waiting for it belong to this request.
        for stream_id in self.held_streams_of(alias) {
            output.cancel(TimerId::UnknownAlias(stream_id));
            self.count_stream(stream_id, request_id);
        }
        // It may want what the others have paused.
        self.resume_data_streams(context, output);
    }

    pub(super) fn alias_of(&self, request_id: RequestId) -> Option<u64> {
        self.tracks.get(&request_id)?.alias
    }

    /// Subgroups that wait for the alias, or for the application.
    pub(super) fn held_streams_of(&self, alias: u64) -> Vec<StreamId> {
        let mut streams = self.held_streams.clone();
        streams.retain(|stream_id| {
            let stream = self.streams.get(stream_id);
            stream.is_some_and(|stream| stream.alias() == Some(alias))
        });
        streams
    }

    fn requests_of(&self, alias: Option<u64>) -> Vec<RequestId> {
        let live = alias.and_then(|alias| self.aliases.get(alias));
        live.map(|live| live.requests.clone()).unwrap_or_default()
    }

    /// We do not want this track, so its data can go.
    pub(super) fn end_alias(&mut self, context: &Context, output: &mut Output, alias: u64) {
        if self.aliases.get(alias).is_some() {
            return; // Another subscription to the same track.
        }
        self.aliases.end(alias, context.now());
        self.held_datagrams.take(alias);
        for stream_id in self.held_streams_of(alias) {
            self.stop_data_stream(context, output, stream_id, ResetStreamErrorCode::CANCELLED);
        }
    }

    fn destination(&self, context: &Context, alias: u64) -> Destination {
        if let Some(live) = self.aliases.get(alias) {
            let is_accepted = |id| self.tracks.get(id).is_some_and(ReceivedTrack::is_accepted);
            return if live.requests.iter().any(is_accepted) {
                Destination::Deliver
            } else {
                Destination::WaitForAnswer
            };
        }
        // Late data of a track that has ended is not worth waiting for. But the
        // publisher may use the alias again, for a SUBSCRIBE that is under way.
        let timeout = context.settings().unknown_alias_timeout;
        let ended_at = self.aliases.ended_at(alias);
        let has_ended = ended_at.is_some_and(|at| context.is_within(timeout, at));
        let is_unanswered =
            |track: &ReceivedTrack| track.selection.state == TrackState::Subscribing;
        if has_ended && !self.tracks.values().any(is_unanswered) {
            Destination::Discard
        } else {
            Destination::WaitForAlias
        }
    }

    // --- Datagrams

    pub(super) fn on_datagram(
        &mut self,
        context: &Context,
        output: &mut Output,
        alias: u64,
        (header, last_in_group, payload): (ObjectHeader, bool, Bytes),
    ) {
        let datagram = HeldDatagram {
            header,
            payload,
            last_in_group,
            at: context.now(),
        };
        match self.destination(context, alias) {
            Destination::Deliver => self.deliver_datagram(context, output, alias, datagram),
            Destination::WaitForAnswer | Destination::WaitForAlias => {
                if !self.held_datagrams.push(alias, datagram) {
                    self.drop_datagram(context, output, alias);
                }
            }
            Destination::Discard => {}
        }
    }

    /// Those that have waited for the alias, or for the application.
    pub(super) fn release_datagrams(&mut self, context: &Context, output: &mut Output, alias: u64) {
        for datagram in self.held_datagrams.take(alias) {
            self.deliver_datagram(context, output, alias, datagram);
        }
    }

    fn drop_datagram(&self, context: &Context, output: &mut Output, alias: u64) {
        for request_id in self.requests_of(Some(alias)) {
            self.stats(context, output, request_id, MoQStatsEvent::DatagramDropped);
        }
    }

    fn deliver_datagram(
        &mut self,
        context: &Context,
        output: &mut Output,
        alias: u64,
        datagram: HeldDatagram,
    ) {
        // Nobody can hold the sender back, so the rest gets lost.
        let limits = context.settings().buffering_thresholds;
        if self.received_bytes >= limits.per_session_receive {
            return self.drop_datagram(context, output, alias);
        }
        let HeldDatagram {
            header,
            payload,
            last_in_group,
            at,
        } = datagram;
        for request_id in self.requests_of(Some(alias)) {
            let track = self.tracks.get(&request_id);
            if track.is_some_and(|track| track.takes(&header)) {
                if self.queues.bytes(request_id) >= limits.per_request_receive {
                    // It must not take the room of the others.
                    self.stats(context, output, request_id, MoQStatsEvent::DatagramDropped);
                    continue;
                }
                let item = TrackItem::Datagram {
                    header: header.clone(),
                    payload: payload.clone(),
                    last_in_group,
                    at,
                };
                self.deliver(context, output, None, request_id, item);
            }
        }
    }

    // --- The state of it all

    /// Something has come, whatever it is for.
    pub(super) fn on_data(&mut self, context: &Context) {
        self.last_data = context.now();
    }

    /// We have waited since `since` for streams that have to come, and the timer has expired.
    /// They may still be on their way, behind other data or because we do not read. `None`: it
    /// was long enough.
    pub(super) fn more_time(&self, context: &Context, since: Instant) -> Option<Duration> {
        let limits = context.settings();
        let busy = if self.paused_streams.is_empty() {
            self.last_data
        } else {
            context.now()
        };
        let quiet = context.now().saturating_duration_since(busy);
        let waited = context.now().saturating_duration_since(since);
        let more = limits
            .publish_done_stream_count_timeout
            .saturating_sub(quiet)
            .min(limits.max_publish_done_timeout.saturating_sub(waited));
        (!more.is_zero()).then_some(more)
    }

    /// Whether the application has to read before it can know the end of the session.
    pub(super) fn has_data(&self) -> bool {
        !self.queues.is_empty()
    }

    /// The application has paused the request, which may have ended since.
    pub(super) fn is_paused(&self, request_id: RequestId) -> bool {
        self.queues.is_blocked(request_id)
    }

    fn add_bytes(&mut self, output: &mut Output, bytes: usize) {
        self.received_bytes += bytes;
        output.set_unread(self.received_bytes);
    }

    fn remove_bytes(&mut self, output: &mut Output, bytes: usize) {
        self.received_bytes -= bytes;
        output.set_unread(self.received_bytes);
    }

    /// About a request that is open.
    fn stats(
        &self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        event: MoQStatsEvent,
    ) {
        if self.tracks.contains_key(&request_id) || self.fetches.contains_key(&request_id) {
            output.subscriber_stats(context, request_id, event);
        }
    }

    /// The session has ended, and with it all requests. What is here already can still be read.
    pub(super) fn end(&mut self, context: &Context, output: &mut Output) {
        self.resume_all_requests(context);
        self.drop_held_streams(context, output);
        self.streams.clear();
        self.held_datagrams = HeldDatagrams::default();
        self.paused_streams.clear();
        self.unread_streams.clear();
    }

    #[cfg(test)]
    pub(super) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("received tracks", self.tracks.len()),
            ("FETCHes", self.fetches.len()),
            ("aliases", self.aliases.len()),
            ("held streams", self.held_streams.len()),
            ("expected FETCHes", self.expected_fetches.len()),
            ("received bytes", self.received_bytes),
            ("undecoded bytes", self.undecoded_bytes),
            ("paused streams", self.paused_streams.len()),
            ("unread streams", self.unread_streams.len()),
            ("queues", self.queues.len()),
        ]
    }

    #[cfg(test)]
    pub(super) fn received_bytes(&self) -> usize {
        self.received_bytes
    }

    #[cfg(test)]
    pub(super) fn held_datagram_bytes(&self) -> usize {
        self.held_datagrams.bytes()
    }

    /// Adds up again what is counted as it goes.
    #[cfg(test)]
    pub(super) fn check(&self) {
        let (mut total, mut undecoded) = (0, 0);
        let mut of_streams: BTreeMap<StreamId, usize> = BTreeMap::new();
        for (stream_id, stream) in &self.streams {
            let waiting = stream.waiting();
            total += waiting;
            undecoded += stream.undecoded;
            stream.codec.check(!stream.is_started);
            assert_eq!(stream.paused, self.paused_streams.contains(stream_id));
            if let Some(since) = stream.unread_since {
                assert!(self.unread_streams.contains(&(since, *stream_id)));
            }
            // Otherwise nobody would ever read it again.
            assert!(
                !stream.paused || stream.bytes > 0 || self.waits_for_requests(stream),
                "{stream_id:?}"
            );
        }
        self.queues.check();
        for queued in self.queues.iter() {
            total += queued.bytes;
            let stream = queued.stream_id.and_then(|id| of_streams.get_mut(&id));
            if let Some(bytes) = stream {
                *bytes += queued.bytes;
            }
        }
        assert_eq!(self.received_bytes, total);
        assert_eq!(self.undecoded_bytes, undecoded);
        for (stream_id, bytes) in of_streams {
            assert_eq!(self.streams[&stream_id].bytes, bytes, "{stream_id:?}");
        }
        self.held_datagrams.check();
    }
}
