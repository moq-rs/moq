//! The relay (section 7): it connects those who publish with those who subscribe.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use moqp::{
    Command, ControlMessage, DataStreamId, Error, Event, FlowControlState, FullTrackName, Goaway,
    MoQPublishError, PublishDoneStatusCode, RequestError, RequestErrorCode, RequestId,
    ResetStreamErrorCode, Timed, TrackData, TrackItem, TrackNamespace,
};

use crate::timers::Timers;
use crate::{CacheSettings, ForwarderSettings, MoQCache, SubscriberId};

mod fetches;
pub(crate) mod item_queue;
mod namespaces;
mod tracks;

use fetches::{FetchId, FetchState};
use namespaces::{NamespaceSubscriber, TracksSubscriber};
use tracks::Track;

/// One of the sessions of a relay. The program that has the sessions gives them their IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct SessionId(pub u64);

impl SessionId {
    /// Creates an ID.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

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
            max_rendezvous_timeout: Duration::from_secs(30),
            max_fetch_bytes: 256 << 10,
            max_tracks_filter_ranges: 4_096,
        }
    }
}

/// Between two instances of the same name, one may still have subscribers that read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct TrackId(u64);

/// A request, and in which session.
type RequestKey = (SessionId, RequestId);

/// What a request of a session is about.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    // Made by the peer, or an offer that we made.
    /// A SUBSCRIBE without an answer.
    Waiting(TrackId),
    Subscriber(TrackId, SubscriberId),
    Fetch(FetchId),
    /// It waits for the publisher's answer.
    TrackStatus,
    PublishNamespace(TrackNamespace),
    SubscribeNamespace,
    SubscribeTracks,

    // To or from a publisher.
    /// Our SUBSCRIBE, or a PUBLISH.
    Upstream(TrackId),
    UpstreamUpdate(TrackId),
    UpstreamFetch(FetchId),
    /// A TRACK_STATUS that we pass on, or that a FETCH needs.
    UpstreamStatus(StatusFor),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusFor {
    Request(RequestKey),
    Fetch(FetchId),
}

/// Whose data goes to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reader {
    Subscriber(TrackId, SubscriberId),
    Fetch(FetchId),
}

#[derive(Debug, Default)]
struct Session {
    requests: BTreeMap<RequestId, Request>,
    next_request: u64,
    /// It has sent GOAWAY, so it gets no new requests.
    is_going_away: bool,
    /// It could not take another stream. Any event may change that.
    is_full: bool,
    /// Who may have something to send.
    ready: BTreeSet<Reader>,
    /// Items that the session had no room for, and whether they wait for `Unblocked`.
    refused: BTreeMap<(RequestId, DataStreamId), (TrackItem, bool)>,
}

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
/// Commands have to go first then. `poll_write` can lead to more of them, even when it returns
/// nothing.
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
    sessions: BTreeMap<SessionId, Session>,
    commands: VecDeque<SessionMessage<Command>>,
    /// Those that are not full, and have something to read.
    ready: BTreeSet<SessionId>,
    timers: Timers<TimerId>,
    next_id: u64,

    tracks: BTreeMap<TrackId, Track>,
    /// Those that can get subscribers.
    names: HashMap<FullTrackName, TrackId>,
    /// Who publishes a namespace, the last one behind the others.
    publishers: BTreeMap<TrackNamespace, Vec<RequestKey>>,
    namespace_subscribers: BTreeMap<RequestKey, NamespaceSubscriber>,
    tracks_subscribers: BTreeMap<RequestKey, TracksSubscriber>,

    cache: Option<MoQCache>,
    fetches: BTreeMap<FetchId, FetchState>,
    /// FETCHes that wait for an object of a subscription.
    waiting_for_live: BTreeSet<FetchId>,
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
            sessions: BTreeMap::new(),
            commands: VecDeque::new(),
            ready: BTreeSet::new(),
            timers: Timers::default(),
            next_id: 0,
            tracks: BTreeMap::new(),
            names: HashMap::new(),
            publishers: BTreeMap::new(),
            namespace_subscribers: BTreeMap::new(),
            tracks_subscribers: BTreeMap::new(),
            cache: settings.cache.map(MoQCache::new),
            fetches: BTreeMap::new(),
            waiting_for_live: BTreeSet::new(),
            settings,
        }
    }

    /// Returns the cache, if the relay has one.
    pub fn cache(&self) -> Option<&MoQCache> {
        self.cache.as_ref()
    }

    /// Returns the number of tracks that somebody publishes or waits for.
    pub fn num_tracks(&self) -> usize {
        self.names.len()
    }

    /// Returns how many bytes wait for subscribers here. Those that wait in their sessions do not
    /// count.
    pub fn buffered_bytes(&self) -> usize {
        let forwarders = self.tracks.values().flat_map(|track| &track.forwarder);
        let tracks: usize = forwarders.map(|forwarder| forwarder.buffered_bytes()).sum();
        let fetches: usize = self.fetches.values().map(FetchState::buffered_bytes).sum();
        let held: usize = self.tracks.values().map(Track::held_bytes).sum();
        tracks + fetches + held
    }

    /// The same, from the items themselves.
    #[cfg(test)]
    pub(crate) fn counted_bytes(&self) -> usize {
        let forwarders = self.tracks.values().flat_map(|track| &track.forwarder);
        let tracks: usize = forwarders.map(|forwarder| forwarder.counted_bytes()).sum();
        let fetches: usize = self.fetches.values().map(FetchState::counted_bytes).sum();
        let held: usize = self.tracks.values().map(Track::counted_held_bytes).sum();
        tracks + fetches + held
    }

    /// What it still remembers. For tests: nothing may be left when all sessions have gone.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        let mut leftovers = vec![
            ("sessions", self.sessions.len()),
            ("commands", self.commands.len()),
            ("ready sessions", self.ready.len()),
            ("timers", usize::from(self.timers.next().is_some())),
            ("tracks", self.tracks.len()),
            ("names", self.names.len()),
            ("publishers", self.publishers.len()),
            ("namespace subscribers", self.namespace_subscribers.len()),
            ("tracks subscribers", self.tracks_subscribers.len()),
            ("fetches", self.fetches.len()),
            ("waiting fetches", self.waiting_for_live.len()),
        ];
        leftovers.retain(|(_, count)| *count > 0);
        leftovers
    }

    // --- Sessions

    /// Adds a session. This comes before anything else about it, and only once.
    pub fn add_session(&mut self, session_id: SessionId) {
        self.sessions.entry(session_id).or_default();
    }

    /// Removes a session that is gone. `Event::Closed` does the same.
    ///
    /// Its subscriptions end, and other publishers take over its tracks if there are any.
    pub fn remove_session(&mut self, session_id: SessionId) {
        // The rest must not choose it any more.
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.is_going_away = true;
        }
        while let Some(session) = self.sessions.get(&session_id)
            && let Some((request_id, _)) = session.requests.first_key_value()
        {
            let request_id = *request_id;
            self.on_request_gone(session_id, request_id);
        }
        self.sessions.remove(&session_id);
        self.ready.remove(&session_id);
        self.commands.retain(|c| c.session_id != session_id);
    }

    /// Says that there may be room for more streams in a session, after it has refused to begin
    /// one.
    pub fn session_ready(&mut self, session_id: SessionId) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.is_full = false;
            self.ready.insert(session_id);
        }
    }

    fn request(&self, key: RequestKey) -> Option<&Request> {
        self.sessions.get(&key.0)?.requests.get(&key.1)
    }

    fn set_request(&mut self, key: RequestKey, request: Request) {
        if let Some(session) = self.sessions.get_mut(&key.0) {
            session.requests.insert(key.1, request);
        }
    }

    /// Nothing more goes there, and nothing that comes from there counts.
    fn remove_request(&mut self, key: RequestKey) -> Option<Request> {
        let session = self.sessions.get_mut(&key.0)?;
        session.refused.retain(|(id, _), _| *id != key.1);
        session.requests.remove(&key.1)
    }

    fn command(&mut self, session_id: SessionId, command: Command) {
        self.commands
            .push_back(SessionMessage::new(session_id, command));
    }

    fn answer(&mut self, key: RequestKey, message: ControlMessage) {
        self.command(key.0, control(key.1, message));
    }

    fn reject(&mut self, key: RequestKey, code: RequestErrorCode, reason: &str) {
        self.answer(key, rejected(code, reason));
    }

    /// A request of ours in this session.
    fn send_request(
        &mut self,
        session_id: SessionId,
        what: Request,
        message: ControlMessage,
    ) -> RequestId {
        let session = self.sessions.entry(session_id).or_default();
        session.next_request += 1;
        let request_id = RequestId::Local(session.next_request);
        session.requests.insert(request_id, what);
        self.command(session_id, control(request_id, message));
        request_id
    }

    /// If it takes new requests.
    fn is_usable(&self, session_id: SessionId) -> bool {
        let session = self.sessions.get(&session_id);
        session.is_some_and(|session| !session.is_going_away)
    }

    fn mark_ready(&mut self, session_id: SessionId, reader: Reader) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.ready.insert(reader);
            if !session.is_full {
                self.ready.insert(session_id);
            }
        }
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
            Event::Goaway(_) => {
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.is_going_away = true;
                }
            }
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
                match self.request(request).cloned() {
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
                    _ => self.answer(key, ControlMessage::RequestUpdateOk(Default::default())),
                }
            }
            ControlMessage::SubscribeOk(ok) => self.on_subscribe_ok(key, ok),
            ControlMessage::PublishOk(ok) => self.on_publish_ok(key, ok),
            ControlMessage::FetchOk(ok) => self.on_fetch_ok(key, ok),
            ControlMessage::TrackStatusOk(ok) => self.on_track_status_answer(key, Ok(ok)),
            ControlMessage::RequestUpdateOk(ok) => self.on_upstream_updated(key, Some(ok)),
            ControlMessage::PublishStateNotify(notify) => {
                if let Some(Request::Upstream(track)) = self.request(key).cloned()
                    && let Some(track) = self.tracks.get_mut(&track)
                    && let (Some(forwarder), Some(largest)) = (&mut track.forwarder, notify.largest)
                {
                    forwarder.update_largest(largest);
                }
            }
            ControlMessage::RequestError(error) => self.on_request_error(key, error),
            // Answers to requests that we do not make, and a GOAWAY for one request, which goes
            // on until its publisher ends it.
            _ => {}
        }
    }

    fn on_request_error(&mut self, key: RequestKey, error: RequestError) {
        match self.request(key).cloned() {
            Some(Request::Upstream(track)) => {
                self.remove_request(key);
                self.on_upstream_refused(track, key, error);
            }
            Some(Request::UpstreamUpdate(_)) => self.on_upstream_updated(key, None),
            Some(Request::UpstreamFetch(fetch)) => {
                self.remove_request(key);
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
        match self.remove_request(key) {
            Some(Request::Waiting(track)) => self.on_waiting_gone(track, key),
            Some(Request::Subscriber(track, id)) => self.on_subscriber_gone(track, id),
            Some(Request::Fetch(fetch)) => self.remove_fetch(fetch),
            Some(Request::PublishNamespace(namespace)) => {
                self.remove_namespace(&namespace, key);
            }
            Some(Request::SubscribeNamespace) => {
                self.namespace_subscribers.remove(&key);
            }
            Some(Request::SubscribeTracks) => {
                self.tracks_subscribers.remove(&key);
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
        if state == FlowControlState::Unblocked
            && let Some(session) = self.sessions.get_mut(&key.0)
            && let Some((_, is_blocked)) = session.refused.get_mut(&(key.1, stream))
        {
            *is_blocked = false;
        }
        let Some((reader, _)) = self.reader(key, stream) else {
            return;
        };
        match reader {
            Reader::Fetch(fetch) => {
                if let Some(fetch) = self.fetches.get_mut(&fetch) {
                    fetch.is_blocked = state == FlowControlState::Blocked;
                }
            }
            Reader::Subscriber(track, id) => {
                if let Some(forwarder) = self.forwarder(track) {
                    forwarder.flow_control(id, stream, state);
                }
            }
        }
        self.mark_ready(key.0, reader);
    }

    fn on_delivery_cancelled(&mut self, key: RequestKey, stream: DataStreamId) {
        if let Some(session) = self.sessions.get_mut(&key.0) {
            session.refused.remove(&(key.1, stream));
        }
        match self.reader(key, stream) {
            Some((Reader::Fetch(fetch), is_fill)) => {
                if !is_fill {
                    self.remove_request(key);
                }
                self.remove_fetch(fetch);
            }
            Some((Reader::Subscriber(track, id), _)) => {
                if let Some(forwarder) = self.forwarder(track) {
                    forwarder.delivery_cancelled(id, stream);
                }
                self.after_track(track);
            }
            None => {}
        }
    }

    /// Who writes to this stream, and whether it is a fill.
    fn reader(&self, key: RequestKey, stream: DataStreamId) -> Option<(Reader, bool)> {
        match self.request(key)? {
            Request::Fetch(fetch) => Some((Reader::Fetch(*fetch), false)),
            Request::Subscriber(track, id) => match FetchId::of_stream(stream) {
                Some(fetch) => Some((Reader::Fetch(fetch), true)),
                None => Some((Reader::Subscriber(*track, *id), false)),
            },
            _ => None,
        }
    }

    fn on_data(&mut self, key: RequestKey, item: TrackItem) {
        match self.request(key) {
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

    fn poll_command(&mut self) -> Option<SessionMessage<Command>> {
        self.commands.pop_front()
    }

    fn poll_data(&mut self) -> Option<SessionMessage<TrackData>> {
        loop {
            let session_id = *self.ready.first()?;
            let session = self.sessions.get_mut(&session_id);
            let Some(session) = session.filter(|session| !session.is_full) else {
                self.ready.remove(&session_id);
                continue;
            };
            let mut refused = session.refused.iter();
            if let Some((key, _)) = refused.find(|(_, (_, is_blocked))| !is_blocked) {
                let key = *key;
                if let Some((item, _)) = session.refused.remove(&key) {
                    let data = TrackData::new(key.0, item);
                    return Some(SessionMessage::new(session_id, data));
                }
            }
            let Some(reader) = session.ready.first().copied() else {
                self.ready.remove(&session_id);
                continue;
            };
            let data = match reader {
                Reader::Subscriber(track, id) => self.read_subscriber(track, id),
                Reader::Fetch(fetch) => self.read_fetch(fetch),
            };
            match data {
                Some(data) => return Some(SessionMessage::new(session_id, data)),
                None => {
                    if let Some(session) = self.sessions.get_mut(&session_id) {
                        session.ready.remove(&reader);
                    }
                }
            }
        }
    }

    /// Returns what some session has to do next. Commands go first, so that a request has its
    /// answer before its data.
    ///
    /// If the session refuses it, that goes to [`action_failed`](Self::action_failed).
    pub fn poll_action(&mut self) -> Option<(SessionId, RelayAction)> {
        loop {
            if let Some(command) = self.poll_command() {
                return Some((command.session_id, RelayAction::Command(command.message)));
            }
            if let Some(data) = self.poll_data() {
                return Some((data.session_id, RelayAction::Data(data.message)));
            }
            // Where the cache ends, looking for data leads to a FETCH.
            if self.commands.is_empty() {
                return None;
            }
        }
    }

    /// Lets the sessions do all that there is to do. Call this whenever the relay has got
    /// something.
    ///
    /// `run` calls `handle_event` or `handle_write` of the session, and returns its result. If the
    /// session is gone, `run` returns [`Error::Closed`].
    pub fn flush(
        &mut self,
        now: Instant,
        mut run: impl FnMut(SessionId, Timed<RelayAction>) -> Result<(), Error>,
    ) {
        self.advance(now);
        while let Some((session_id, action)) = self.poll_action() {
            if let Err(error) = run(session_id, Timed::new(now, action.clone())) {
                self.action_failed(session_id, action, error);
            }
        }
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
                self.answer(key, ControlMessage::RequestError(error.into()));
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
            && let Some(session) = self.sessions.get_mut(&session_id)
        {
            let is_begin = matches!(
                data.item,
                TrackItem::BeginSubgroup { .. }
                    | TrackItem::BeginFill { .. }
                    | TrackItem::BeginFetch { .. }
            );
            // It comes again: a new stream when the session has room, the rest when the stream
            // has.
            session.is_full |= is_begin;
            session
                .refused
                .insert((data.request_id, stream), (data.item, !is_begin));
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
            ) => self.write_first(
                key,
                TrackItem::EndOfUnknownRange {
                    data_stream_id,
                    end,
                },
            ),
            // And what draft 22 cannot.
            (TrackItem::PublishDone(mut done), Error::NotSupported(_)) => {
                done.status_code = PublishDoneStatusCode::TRACK_ENDED;
                self.write_first(key, TrackItem::PublishDone(done));
            }
            (item, _) => {
                if let Some(data_stream_id) = stream {
                    // Mostly, it has ended already, and an event says so.
                    self.on_delivery_cancelled(key, data_stream_id);
                    if !matches!(item, TrackItem::Reset { .. }) {
                        let code = ResetStreamErrorCode::INTERNAL_ERROR;
                        self.write_first(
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

    /// Before anything else for this request.
    fn write_first(&mut self, key: RequestKey, item: TrackItem) {
        // Items without a stream need a name here, too.
        let stream = item.data_stream_id().unwrap_or(DataStreamId::new(u64::MAX));
        if let Some(session) = self.sessions.get_mut(&key.0) {
            session.refused.insert((key.1, stream), (item, false));
            self.ready.insert(key.0);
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
                TimerId::Track(track) => {
                    let now = self.now();
                    if let Some(forwarder) = self.forwarder(track) {
                        forwarder.handle_timeout(now);
                    }
                    self.after_track(track);
                }
            }
        }
    }

    /// Asks the peers of all sessions to go. The sessions end when their requests have ended, or
    /// after the timeout.
    pub fn goaway(&mut self, goaway: &Goaway) {
        for session_id in self.sessions.keys() {
            let command = Command::Goaway(goaway.clone());
            self.commands
                .push_back(SessionMessage::new(*session_id, command));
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
        for session_id in self.sessions.keys().copied().collect::<Vec<_>>() {
            self.remove_session(session_id);
        }
        Ok(())
    }
}
