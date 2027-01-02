//! The relay (section 7): it connects those who publish with those who subscribe.
//!
//! [`MoQRelay`] consists of parts. Each has its own fields, which nobody else can change, and does
//! not know the others:
//!
//! - `peers`: the sessions, what each of their requests is about, and what goes to them.
//! - `tracks`: who reads each track, and its one subscription to a publisher.
//! - `namespaces`: who publishes which namespace, and who wants to hear of namespaces and tracks.
//! - `fetches`: the FETCHes and fills that are going on.
//!
//! A part gets what it needs as arguments, and returns what has to happen elsewhere. The relay
//! asks one part, and gives the answer to the next. This is in the other modules, which have the
//! names of the messages that they handle. This one tells them apart.

use std::time::{Duration, Instant};

use moqp::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{ControlMessage, Goaway, RequestError};
use moqp::object::{DataStreamId, TrackItem};
use moqp::track::TrackNamespace;
use moqp::transport::FlowControlState;
use moqp::{Command, Error, Event, MoQPublishError, RequestId, Timed, TrackData};

use crate::timers::Timers;
use crate::{CacheSettings, ForwarderSettings, MoQCache};

mod fetch;
mod fetches;
mod namespaces;
mod peers;
mod publish;
mod publish_namespace;
mod subscribe;
mod subscribe_namespace;
mod subscribe_tracks;
mod track_status;
mod tracks;

#[cfg(test)]
mod test;

use fetches::{FetchId, Fetches};
use namespaces::Namespaces;
use peers::{Next, Peers, Reader, Request, begins_stream};
use tracks::Tracks;

/// One of the sessions of a relay, which gives out these IDs. None is ever used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub(crate) u64);

/// A message with its session: what the session has to say, or what it is told.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionMessage<T> {
    /// The session.
    pub session_id: SessionId,
    /// What it says, or what it has to do.
    pub message: T,
}

impl<T> SessionMessage<T> {
    /// Creates a message.
    pub const fn new(session_id: SessionId, message: T) -> Self {
        Self {
            session_id,
            message,
        }
    }
}

/// What a session has to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // As `Command`.
pub enum RelayAction {
    /// Goes to `handle_event` of the session.
    Command(Command),
    /// Goes to `handle_write` of the session.
    Data(TrackData),
}

/// The limits and the rules of a relay.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RelaySettings {
    /// The limits of the cache, which is on by default.
    ///
    /// With `None` there is no cache. Every FETCH goes to the publisher then, and nobody looks for
    /// malformed tracks.
    pub cache: Option<CacheSettings>,
    /// How much of each track may wait for subscribers that are behind.
    pub forwarder: ForwarderSettings,
    /// The prefix of all namespaces that may be published here. The default is empty, which allows
    /// everything.
    pub allowed_namespace_prefix: TrackNamespace,
    /// Who has a track that two sessions want to publish. The default is
    /// [`LastWins`](PublisherPolicy::LastWins).
    pub publisher_policy: PublisherPolicy,
    /// How long a SUBSCRIBE may wait for its publisher. The default is 30 seconds.
    ///
    /// One that asks for a longer time waits only so long (section 9.20.12).
    pub max_rendezvous_timeout: Duration,
    /// How many bytes of one FETCH, or of one fill, may wait for the subscriber. The default is 256
    /// KiB.
    ///
    /// If there is more, the publisher has to wait.
    pub max_fetch_bytes: usize,
    /// How many ranges the filters of all SUBSCRIBE_TRACKS may have together. The default is 4,096.
    ///
    /// Every new track is compared with all of them. Whoever wants more is refused (section 7.5).
    pub max_tracks_filter_ranges: usize,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            cache: Some(CacheSettings::default()),
            forwarder: ForwarderSettings::default(),
            allowed_namespace_prefix: TrackNamespace::default(),
            publisher_policy: PublisherPolicy::default(),
            max_rendezvous_timeout: Duration::from_secs(30),
            max_fetch_bytes: 256 << 10,
            max_tracks_filter_ranges: 4_096,
        }
    }
}

impl RelaySettings {
    /// Sets [`cache`](Self::cache).
    #[must_use]
    pub fn with_cache(mut self, cache: CacheSettings) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Sets [`forwarder`](Self::forwarder).
    #[must_use]
    pub fn with_forwarder(mut self, forwarder: ForwarderSettings) -> Self {
        self.forwarder = forwarder;
        self
    }

    /// Sets [`allowed_namespace_prefix`](Self::allowed_namespace_prefix).
    #[must_use]
    pub fn with_allowed_namespace_prefix(
        mut self,
        allowed_namespace_prefix: TrackNamespace,
    ) -> Self {
        self.allowed_namespace_prefix = allowed_namespace_prefix;
        self
    }

    /// Sets [`publisher_policy`](Self::publisher_policy).
    #[must_use]
    pub fn with_publisher_policy(mut self, publisher_policy: PublisherPolicy) -> Self {
        self.publisher_policy = publisher_policy;
        self
    }

    /// Sets [`max_rendezvous_timeout`](Self::max_rendezvous_timeout).
    #[must_use]
    pub fn with_max_rendezvous_timeout(mut self, max_rendezvous_timeout: Duration) -> Self {
        self.max_rendezvous_timeout = max_rendezvous_timeout;
        self
    }

    /// Sets [`max_fetch_bytes`](Self::max_fetch_bytes).
    #[must_use]
    pub fn with_max_fetch_bytes(mut self, max_fetch_bytes: usize) -> Self {
        self.max_fetch_bytes = max_fetch_bytes;
        self
    }

    /// Sets [`max_tracks_filter_ranges`](Self::max_tracks_filter_ranges).
    #[must_use]
    pub fn with_max_tracks_filter_ranges(mut self, max_tracks_filter_ranges: usize) -> Self {
        self.max_tracks_filter_ranges = max_tracks_filter_ranges;
        self
    }
}

/// Who has a track when a PUBLISH comes and another session publishes the same track already
/// (section 7.3).
///
/// This is only about PUBLISH. Any number of sessions may publish a namespace, and the relay asks
/// the newest of those with the longest one. So this alone does not decide who may publish what:
/// see [the program's part](crate#who-may-do-what).
///
/// A session can always replace a PUBLISH of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PublisherPolicy {
    /// The new one. The old one is cancelled, and the subscribers go on without a break.
    ///
    /// A publisher that has lost its connection can return at once. But anybody who knows the name
    /// of a track can take it over.
    #[default]
    LastWins,
    /// The old one, as long as it is there. The new one gets a REQUEST_ERROR with the code
    /// [`UNINTERESTED`](moqp::code::RequestErrorCode::UNINTERESTED), and may try again later.
    ///
    /// The price: a publisher that has lost its connection without a word can only return when its
    /// old session has timed out. In `moqt`, that takes 30 seconds by default.
    FirstWins,
}

/// What a [`MoQRelay`] has in its memory, and why. What waits in the sessions is not in there.
///
/// The bytes of the data are counted as
/// [`TrackItem::buffered_size`](moqp::object::TrackItem::buffered_size) does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RelayBacklog {
    /// Subgroups of subscriptions, for subscribers that are behind. Each item counts once, however
    /// many of them wait for it.
    pub subgroup_bytes: usize,
    /// How many datagrams wait. Each counts once for each subscriber.
    pub datagrams: usize,
    /// The bytes of the datagrams. Each counts once for each subscriber, although they share the
    /// payload.
    pub datagram_bytes: usize,
    /// How many items were refused by a session that had no room. They come again.
    ///
    /// There is at most one for each open stream. They are beyond
    /// [`ForwarderSettings::max_bytes`], because the forwarder has given them out already.
    pub refused_items: usize,
    /// The bytes of the refused items.
    pub refused_bytes: usize,
    /// Objects of publishers that have not answered an update yet.
    pub held_bytes: usize,
    /// What FETCHes and fills have for subscribers that are behind, and what has come before the
    /// answer to it.
    pub fetch_bytes: usize,
    /// The cache, which is meant to stay. This is [`MoQCache::cached_bytes`].
    pub cache_bytes: usize,
    /// How many commands wait for [`flush`](MoQRelay::flush). This is
    /// [`num_commands`](MoQRelay::num_commands).
    pub commands: usize,
    /// The bytes of the commands, as
    /// [`Command::buffered_size`](moqp::Command::buffered_size) counts them.
    pub command_bytes: usize,
    /// How many namespaces have come or gone without a word to a subscriber yet. Each counts once for
    /// each subscriber. One that has come and gone again does not count.
    pub namespace_changes: usize,
}

/// Between two instances of the same name, one may still have subscribers that read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct TrackId(u64);

/// A request, and in which session.
type RequestKey = (SessionId, RequestId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TimerId {
    /// Nobody has published the track in time.
    Rendezvous(TrackId, SessionId, RequestId),
    /// The publisher has refused our SUBSCRIBE because of a PUBLISH that does not come.
    Refusal(TrackId),
    Fetch(FetchId),
    /// The forwarder of this track has something that goes stale.
    Track(TrackId),
}

/// A relay: takes what all sessions have to say, and tells them what to do.
///
/// It has no I/O and reads no clock, like a session. The [crate documentation](crate) shows how to
/// drive it. Its messages are those of the sessions, with the ID of the session in front
/// ([`SessionMessage`]):
///
/// - [`handle_event`](sansio::Protocol::handle_event) and
///   [`handle_read`](sansio::Protocol::handle_read) take the events and the data of the sessions.
/// - [`flush`](Self::flush) passes commands and data on to the sessions, and does what is needed if
///   one of them refuses something.
///
/// Instead of `flush`, a program can use [`poll_action`](Self::poll_action), or
/// [`poll_event`](sansio::Protocol::poll_event) and [`poll_write`](sansio::Protocol::poll_write).
/// Commands go first: `poll_write` returns nothing while one waits. It can lead to more of them,
/// so there is nothing left to do only when both have returned nothing, one after the other.
///
/// # Which publisher
///
/// For each track there is one subscription to one publisher, however many subscribers there are,
/// and whatever draft each of them speaks. If there are several publishers, the one with the
/// longest namespace gets the SUBSCRIBE, and among those the last one that has come. If it goes
/// away, the next one takes over.
#[derive(Debug)]
pub struct MoQRelay {
    settings: RelaySettings,
    now: Instant,
    peers: Peers,
    timers: Timers<TimerId>,
    next_id: u64,

    tracks: Tracks,
    namespaces: Namespaces,

    cache: Option<MoQCache>,
    fetches: Fetches,
}

fn control(request_id: RequestId, message: ControlMessage) -> Command {
    Command::Control {
        request_id,
        message,
    }
}

fn rejected(code: RequestErrorCode, reason: &str) -> ControlMessage {
    ControlMessage::RequestError(RequestError::new(code, reason))
}

fn cancelled(request_id: RequestId) -> Command {
    Command::Cancel {
        request_id,
        code: Some(ResetStreamErrorCode::CANCELLED),
    }
}

impl MoQRelay {
    /// Creates a relay without sessions.
    pub fn new(now: Instant, settings: RelaySettings) -> Self {
        Self {
            now,
            peers: Peers::default(),
            timers: Timers::default(),
            next_id: 0,
            tracks: Tracks::default(),
            namespaces: Namespaces::default(),
            cache: settings
                .cache
                .filter(CacheSettings::is_on)
                .map(MoQCache::new),
            fetches: Fetches::default(),
            settings,
        }
    }

    /// Returns the cache, if the relay has one.
    pub fn cache(&self) -> Option<&MoQCache> {
        self.cache.as_ref()
    }

    /// Returns the number of tracks that somebody publishes or waits for.
    pub fn num_tracks(&self) -> usize {
        self.tracks.num_named()
    }

    /// Returns how many commands wait for [`flush`](Self::flush).
    ///
    /// One event can lead to a command for every session, because a PUBLISH goes to everybody with a
    /// fitting SUBSCRIBE_TRACKS. It can also lead to one for every track, when a new SUBSCRIBE_TRACKS
    /// fits them all. So a host that does not call `flush` until it returns `false`
    /// should take no more events while there are many. Data leads to few commands.
    pub fn num_commands(&self) -> usize {
        self.peers.num_commands()
    }

    /// Returns how much is in the relay, and why.
    ///
    /// This goes through all tracks and sessions, so it is not for every packet.
    pub fn backlog(&self) -> RelayBacklog {
        let mut backlog = RelayBacklog {
            cache_bytes: self.cache.as_ref().map_or(0, MoQCache::cached_bytes),
            fetch_bytes: self.fetches.buffered_bytes(),
            held_bytes: self.tracks.held_bytes(),
            commands: self.peers.num_commands(),
            command_bytes: self.peers.commands().map(Command::buffered_size).sum(),
            namespace_changes: self.namespaces.num_changed(),
            ..RelayBacklog::default()
        };
        for forwarder in self.tracks.backlogs() {
            backlog.subgroup_bytes += forwarder.subgroup_bytes;
            backlog.datagrams += forwarder.datagrams;
            backlog.datagram_bytes += forwarder.datagram_bytes;
        }
        for item in self.peers.refused() {
            backlog.refused_items += 1;
            backlog.refused_bytes += item.buffered_size();
        }
        backlog
    }

    /// The bytes of all queues, from the items themselves.
    #[cfg(test)]
    pub(crate) fn counted_bytes(&self) -> usize {
        self.tracks.counted_bytes() + self.fetches.counted_bytes()
    }

    /// What it still remembers. For tests: nothing may be left when all sessions have gone.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        let mut leftovers = vec![("timers", usize::from(self.timers.next().is_some()))];
        leftovers.extend(self.peers.leftovers());
        leftovers.extend(self.namespaces.leftovers());
        leftovers.extend(self.tracks.leftovers());
        leftovers.extend(self.fetches.leftovers());
        leftovers.retain(|(_, count)| *count > 0);
        leftovers
    }

    // --- Sessions

    /// Adds a session, and returns its ID. This comes before anything else about it.
    pub fn add_session(&mut self) -> SessionId {
        self.peers.add()
    }

    /// Removes a session that is gone. `Event::Closed` does the same.
    ///
    /// Its subscriptions end, and other publishers take over its tracks if there are any.
    pub fn remove_session(&mut self, session_id: SessionId) {
        // The rest must not choose it any more.
        self.peers.set_going_away(session_id);
        while let Some(request_id) = self.peers.first_request(session_id) {
            self.on_request_gone(session_id, request_id);
        }
        self.peers.remove(session_id);
    }

    /// Says that there may be room for more streams in a session, after it has refused to begin
    /// one.
    pub fn session_ready(&mut self, session_id: SessionId) {
        self.peers.has_room(session_id);
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    // --- What comes from the sessions

    fn on_event(&mut self, session_id: SessionId, event: Event) {
        self.session_ready(session_id);
        match event {
            Event::Control {
                request_id,
                message,
            } => self.on_message((session_id, request_id), message),
            Event::Cancel { request_id, .. } => self.on_request_gone(session_id, request_id),
            Event::FlowControl {
                request_id,
                data_stream_id,
                state,
            } => self.on_flow_control((session_id, request_id), data_stream_id, state),
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                ..
            } => self.on_delivery_cancelled((session_id, request_id), data_stream_id),
            Event::Goaway(_) => self.peers.set_going_away(session_id),
            Event::Closed { .. } => self.remove_session(session_id),
            // About this session only, or a report.
            _ => {}
        }
    }

    fn on_message(&mut self, key: RequestKey, message: ControlMessage) {
        match message {
            ControlMessage::Subscribe(request) => self.on_subscribe(key, request),
            ControlMessage::Publish(request) => self.on_publish(key, request),
            ControlMessage::Fetch(request) => self.on_fetch(key, request),
            ControlMessage::TrackStatus(request) => self.on_track_status(key, request),
            ControlMessage::PublishNamespace(request) => self.on_publish_namespace(key, request),
            ControlMessage::SubscribeNamespace(request) => {
                self.on_subscribe_namespace(key, request);
            }
            ControlMessage::SubscribeTracks(request) => self.on_subscribe_tracks(key, request),
            ControlMessage::RequestUpdate(update) => {
                let request = (key.0, update.existing_request_id);
                match self.peers.request(request).cloned() {
                    Some(Request::Subscriber(track, id)) => {
                        self.on_subscription_update(key, track, id, update.params);
                    }
                    Some(Request::SubscribeNamespace) => {
                        self.on_namespace_update(key, request, update.params);
                    }
                    Some(Request::SubscribeTracks) => {
                        self.on_tracks_update(key, request, update.params);
                    }
                    // The priority of a FETCH is for its session, and the rest has nothing that
                    // could change here.
                    _ => self
                        .peers
                        .answer(key, ControlMessage::RequestUpdateOk(Default::default())),
                }
            }
            ControlMessage::SubscribeOk(ok) => self.on_subscribe_ok(key, ok),
            ControlMessage::PublishOk(ok) => self.on_publish_ok(key, ok),
            ControlMessage::FetchOk(ok) => self.on_fetch_ok(key, ok),
            ControlMessage::TrackStatusOk(ok) => self.on_track_status_answer(key, Ok(ok)),
            ControlMessage::RequestUpdateOk(ok) => self.on_upstream_updated(key, Some(ok)),
            ControlMessage::PublishStateNotify(notify) => {
                if let Some(Request::Upstream(track)) = self.peers.request(key)
                    && let Some(track) = self.tracks.get_mut(*track)
                    && let Some(largest) = notify.largest
                {
                    track.update_largest(largest);
                }
            }
            ControlMessage::RequestError(error) => self.on_request_error(key, error),
            // Answers to requests that we do not make, and a GOAWAY for one request, which goes
            // on until its publisher ends it.
            _ => {}
        }
    }

    fn on_request_error(&mut self, key: RequestKey, error: RequestError) {
        match self.peers.request(key).cloned() {
            Some(Request::Upstream(track)) => {
                self.peers.remove_request(key);
                self.on_upstream_refused(track, key, error);
            }
            Some(Request::UpstreamUpdate(_)) => self.on_upstream_updated(key, None),
            Some(Request::UpstreamFetch(fetch)) => {
                self.peers.remove_request(key);
                self.on_upstream_fetch_failed(fetch, error);
            }
            Some(Request::UpstreamStatus(_)) => self.on_track_status_answer(key, Err(error)),
            // The subscriber does not want what we have offered.
            Some(Request::Subscriber(..)) => self.on_request_gone(key.0, key.1),
            _ => {}
        }
    }

    /// The request has ended, and the peer knows.
    fn on_request_gone(&mut self, session_id: SessionId, request_id: RequestId) {
        let key = (session_id, request_id);
        match self.peers.remove_request(key) {
            Some(Request::Waiting(track)) => self.on_waiting_gone(track, key),
            Some(Request::Subscriber(track, id)) => self.on_subscriber_gone(track, id),
            Some(Request::Fetch(fetch)) => self.remove_fetch(fetch),
            Some(Request::PublishNamespace(namespace)) => {
                self.remove_namespace(&namespace, key);
            }
            Some(Request::SubscribeNamespace) => self.namespaces.unsubscribe(key),
            Some(Request::SubscribeTracks) => {
                self.namespaces.unsubscribe_tracks(key);
                self.remove_offers(key);
            }
            Some(Request::Upstream(track)) => self.on_upstream_lost(track, key, "it has gone"),
            Some(Request::UpstreamUpdate(track)) => self.on_update_answered(track, key, None),
            Some(Request::UpstreamFetch(fetch)) => {
                let error = RequestError::new(RequestErrorCode::INTERNAL_ERROR, "it has gone");
                self.on_upstream_fetch_failed(fetch, error);
            }
            Some(Request::UpstreamStatus(status)) => {
                let error = RequestError::new(RequestErrorCode::INTERNAL_ERROR, "it has gone");
                self.on_status(status, key.0, Err(error));
            }
            Some(Request::TrackStatus) | None => {}
        }
    }

    fn on_flow_control(&mut self, key: RequestKey, stream: DataStreamId, state: FlowControlState) {
        if state == FlowControlState::Unblocked {
            self.peers.unblock(key, stream);
        }
        let Some((reader, _)) = self.reader(key, stream) else {
            return;
        };
        match reader {
            Reader::Fetch(fetch) => {
                if let Some(fetch) = self.fetches.get_mut(fetch) {
                    fetch.set_blocked(state == FlowControlState::Blocked);
                }
            }
            Reader::Subscriber(track, id) => {
                if let Some(track) = self.tracks.get_mut(track) {
                    track.flow_control(id, stream, state);
                }
            }
        }
        self.peers.mark_ready(key.0, reader);
    }

    fn on_delivery_cancelled(&mut self, key: RequestKey, stream: DataStreamId) {
        self.peers.forget_refused(key, stream);
        match self.reader(key, stream) {
            Some((Reader::Fetch(fetch), is_fill)) => {
                if !is_fill {
                    self.peers.remove_request(key);
                }
                self.remove_fetch(fetch);
            }
            Some((Reader::Subscriber(track, id), _)) => {
                if let Some(track) = self.tracks.get_mut(track) {
                    track.delivery_cancelled(id, stream);
                }
                self.after_track(track);
            }
            None => {}
        }
    }

    /// Who writes to this stream, and whether it is a fill.
    fn reader(&self, key: RequestKey, stream: DataStreamId) -> Option<(Reader, bool)> {
        match self.peers.request(key)? {
            Request::Fetch(fetch) => Some((Reader::Fetch(*fetch), false)),
            Request::Subscriber(track, id) => match FetchId::of_stream(stream) {
                Some(fetch) => Some((Reader::Fetch(fetch), true)),
                None => Some((Reader::Subscriber(*track, *id), false)),
            },
            _ => None,
        }
    }

    fn on_data(&mut self, key: RequestKey, item: TrackItem) {
        match self.peers.request(key) {
            Some(Request::Upstream(track)) => {
                let track = *track;
                self.on_live_item(track, key, item);
            }
            Some(Request::UpstreamFetch(fetch)) => {
                let fetch = *fetch;
                self.on_fetched_item(fetch, key, item);
            }
            // We have ended it, and this was on its way.
            _ => {}
        }
    }

    // --- What goes to the sessions

    /// Nothing while a command waits. It may be the answer that this data needs, and whoever asks
    /// in the wrong order only loses time then.
    fn poll_data(&mut self) -> Option<SessionMessage<TrackData>> {
        while !self.peers.has_commands() {
            match self.peers.poll_next()? {
                Next::Again(data) => return Some(data),
                Next::Read(session_id, reader) => {
                    if let Some(data) = self.read(session_id, reader) {
                        return Some(data);
                    }
                }
                Next::Command(_) | Next::News(_) => unreachable!("there are none"),
            }
        }
        None
    }

    fn poll_command(&mut self) -> Option<SessionMessage<Command>> {
        loop {
            match self.peers.poll_command()? {
                Next::Command(command) => return Some(command),
                Next::News(key) => {
                    if let Some(news) = self.poll_news(key) {
                        return Some(news);
                    }
                }
                Next::Again(_) | Next::Read(..) => unreachable!("only commands"),
            }
        }
    }

    fn read(&mut self, session_id: SessionId, reader: Reader) -> Option<SessionMessage<TrackData>> {
        let data = match reader {
            Reader::Subscriber(track, id) => self.read_subscriber(track, id),
            Reader::Fetch(fetch) => self.read_fetch(fetch),
        };
        if data.is_none() {
            self.peers.mark_read(session_id, reader);
        }
        Some(SessionMessage::new(session_id, data?))
    }

    /// Returns what some session has to do next. Sessions take turns. Each of them gets its
    /// commands first, so that a request has its answer before its data. News about namespaces and data
    /// alternate after that.
    ///
    /// If the session refuses it, that goes to [`action_failed`](Self::action_failed).
    pub fn poll_action(&mut self) -> Option<(SessionId, RelayAction)> {
        let as_command = |it: SessionMessage<_>| (it.session_id, RelayAction::Command(it.message));
        let as_data = |it: SessionMessage<_>| (it.session_id, RelayAction::Data(it.message));
        loop {
            let action = match self.peers.poll_next()? {
                Next::Command(command) => Some(as_command(command)),
                Next::News(key) => self.poll_news(key).map(as_command),
                Next::Again(data) => Some(as_data(data)),
                Next::Read(session_id, reader) => self.read(session_id, reader).map(as_data),
            };
            if action.is_some() {
                return action;
            }
        }
    }

    /// Lets the sessions do what there is to do. Call this whenever the relay has got something.
    ///
    /// It stops after `max_actions`, and returns `true` then: there may be more, so call it again
    /// soon. With zero, it never gets anywhere. In between, a host can let others have the relay.
    /// Large FETCHes can have any number of actions. Sessions take turns, so nobody waits for all of
    /// them.
    ///
    /// If a host takes new events before this has returned `false`, it should look at
    /// [`num_commands`](Self::num_commands), or they may pile up.
    ///
    /// `run` calls `handle_event` or `handle_write` of the session, and returns its result. If the
    /// session is gone, `run` returns [`Error::Closed`].
    #[must_use = "there may be more to do"]
    pub fn flush(
        &mut self,
        now: Instant,
        max_actions: usize,
        mut run: impl FnMut(SessionId, Timed<RelayAction>) -> Result<(), Error>,
    ) -> bool {
        self.advance(now);
        for _ in 0..max_actions {
            let Some((session_id, action)) = self.poll_action() else {
                return false;
            };
            if let Err(error) = run(session_id, Timed::new(now, action.clone())) {
                self.action_failed(session_id, action, error);
            }
        }
        true
    }

    /// Says that a session has refused an action. Only programs that do not use
    /// [`flush`](Self::flush) need this.
    pub fn action_failed(&mut self, session_id: SessionId, action: RelayAction, error: Error) {
        match action {
            RelayAction::Command(command) => self.command_failed(session_id, command, error),
            RelayAction::Data(data) => self.data_failed(session_id, data, error),
        }
    }

    fn command_failed(&mut self, session_id: SessionId, command: Command, error: Error) {
        let Command::Control {
            request_id,
            message,
        } = command
        else {
            return; // It has ended already.
        };
        let key = (session_id, request_id);
        match message {
            // We hear no more of them.
            ControlMessage::Fetch(_) if matches!(error, Error::NotSupported(_)) => {
                self.on_fetch_not_supported(key, error);
            }
            ControlMessage::Publish(publish) => self.on_offer_failed(key, &publish.full_track_name),
            ControlMessage::Subscribe(_)
            | ControlMessage::Fetch(_)
            | ControlMessage::TrackStatus(_) => self.on_request_error(key, error.into()),
            // It has ended, and its PUBLISH_DONE is on the way, behind the last objects.
            ControlMessage::RequestUpdate(_)
                if matches!(error, Error::UnknownId | Error::Closed) =>
            {
                self.on_upstream_updated(key, None);
            }
            ControlMessage::RequestUpdate(update) => {
                self.on_update_refused(key, (session_id, update.existing_request_id), &error);
            }
            // Answers. If the request is gone, an event says so.
            _ if matches!(error, Error::UnknownId | Error::Closed) => {}
            ControlMessage::SubscribeOk(_)
            | ControlMessage::FetchOk(_)
            | ControlMessage::PublishOk(_)
            | ControlMessage::TrackStatusOk(_)
            | ControlMessage::RequestUpdateOk(_) => {
                self.peers
                    .answer(key, ControlMessage::RequestError(error.into()));
                self.on_request_gone(session_id, request_id);
            }
            _ => {}
        }
    }

    fn data_failed(&mut self, session_id: SessionId, data: TrackData, error: Error) {
        let key = (session_id, data.request_id);
        let stream = data.item.data_stream_id();
        let too_far_behind = Error::MoQPublishError(MoQPublishError::TooFarBehind);
        if error == too_far_behind
            && let Some(stream) = stream
        {
            let is_begin = begins_stream(&data.item);
            self.peers.refuse(key, stream, data.item);
            if !is_begin {
                self.on_flow_control(key, stream, FlowControlState::Blocked);
            }
            return;
        }
        match (data.item, error) {
            (_, Error::Closed) => {}
            // What draft 18 cannot say.
            (
                TrackItem::EndOfTimedOutRange {
                    data_stream_id,
                    end,
                },
                Error::NotSupported(_),
            ) => self.peers.write_first(
                key,
                TrackItem::EndOfUnknownRange {
                    data_stream_id,
                    end,
                },
            ),
            // And what draft 22 cannot.
            (TrackItem::PublishDone(mut done), Error::NotSupported(_)) => {
                done.status_code = PublishDoneStatusCode::TRACK_ENDED;
                self.peers.write_first(key, TrackItem::PublishDone(done));
            }
            (item, _) => {
                if let Some(data_stream_id) = stream {
                    // Mostly, it has ended already, and an event says so.
                    self.on_delivery_cancelled(key, data_stream_id);
                    if !matches!(item, TrackItem::Reset { .. }) {
                        let code = ResetStreamErrorCode::INTERNAL_ERROR;
                        self.peers.write_first(
                            key,
                            TrackItem::Reset {
                                data_stream_id,
                                code,
                            },
                        );
                    }
                }
            }
        }
    }

    // --- Time

    fn advance(&mut self, now: Instant) {
        self.now = self.now.max(now);
    }

    /// The last time that anybody has told.
    fn now(&self) -> Instant {
        self.now
    }

    fn on_timeouts(&mut self) {
        while let Some(timer) = self.timers.pop_expired(self.now()) {
            match timer {
                TimerId::Rendezvous(track, session_id, request_id) => {
                    self.on_rendezvous_timeout(track, (session_id, request_id));
                }
                TimerId::Refusal(track) => self.on_refusal_timeout(track),
                TimerId::Fetch(fetch) => self.on_fetch_timeout(fetch),
                TimerId::Track(track_id) => {
                    let now = self.now();
                    if let Some(track) = self.tracks.get_mut(track_id) {
                        track.handle_timeout(now);
                    }
                    self.after_track(track_id);
                }
            }
        }
    }

    /// Asks the peers of all sessions to go. The sessions end when their requests have ended, or
    /// after the timeout.
    pub fn goaway(&mut self, goaway: &Goaway) {
        for session_id in self.peers.ids() {
            self.peers
                .command(session_id, Command::Goaway(goaway.clone()));
        }
    }
}

/// `Rin`, `Ein`: from the sessions. `Wout`, `Eout`: for them. The relay writes nothing on its own
/// account and reads nothing, so the other two are empty.
impl sansio::Protocol<Timed<SessionMessage<TrackData>>, (), Timed<SessionMessage<Event>>>
    for MoQRelay
{
    type Rout = ();
    type Wout = Timed<SessionMessage<TrackData>>;
    type Eout = Timed<SessionMessage<Command>>;
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, data: Timed<SessionMessage<TrackData>>) -> Result<(), Error> {
        self.advance(data.now);
        let SessionMessage {
            session_id,
            message,
        } = data.message;
        self.on_data((session_id, message.request_id), message.item);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<()> {
        None
    }

    fn handle_write(&mut self, (): ()) -> Result<(), Error> {
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.poll_data().map(|data| Timed::new(self.now(), data))
    }

    fn handle_event(&mut self, event: Timed<SessionMessage<Event>>) -> Result<(), Error> {
        self.advance(event.now);
        self.on_event(event.message.session_id, event.message.message);
        Ok(())
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        self.poll_command()
            .map(|command| Timed::new(self.now(), command))
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.advance(now);
        self.on_timeouts();
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.timers.next()
    }

    fn close(&mut self, now: Instant) -> Result<(), Error> {
        self.advance(now);
        for session_id in self.peers.ids() {
            self.remove_session(session_id);
        }
        Ok(())
    }
}
