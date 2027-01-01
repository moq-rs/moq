//! One session with one peer: the state machine at the center of this crate.
//!
//! The modules below each have one part of it. Those with the name of a message handle that message
//! in both directions. The others:
//!
//! - `setup` and `goaway`: how a session begins and ends.
//! - `streams`: the streams of the peer, from their first byte to their last, and the statistics.
//! - `bidi_stream_control`: what all requests have in common.
//! - `track_publisher` and `stream_publisher`: the data that we send.
//! - `track_receive_state` and `fetch_stream`: the data that we receive.
//! - `fill`: the fills of subscriptions.

pub(crate) mod bidi_stream_control;
mod fetch;
mod fetch_stream;
mod fill;
mod goaway;
pub(crate) mod joining_fetch;
mod namespaces;
mod publish;
mod publish_namespace;
pub(crate) mod range_filters;
mod request_update;
pub(crate) mod setup;
pub(crate) mod stream_publisher;
pub(crate) mod streams;
mod subscribe;
mod subscribe_namespace;
mod subscribe_tracks;
mod track_publisher;
pub(crate) mod track_receive_state;
mod track_status;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use self::bidi_stream_control::Request;
pub(crate) use self::bidi_stream_control::TrackSettings;
use self::fetch_stream::ExpectedFetch;
use self::stream_publisher::{SendRoom, UnsentBytes};
use self::streams::{EarlyStreams, PeerStream};
use self::track_receive_state::{HeldDatagrams, PausedData, QueuedData, TrackAliases};
use crate::egress_ack_tracker::EgressAckTracker;
use crate::error::ParseError;
use crate::event_queue::EventQueue;
use crate::framer::{Frame, StreamContext, write_frame};
use crate::peer_request_ids::PeerRequestIds;
use crate::timers::{TimerId, Timers};
use crate::uni_stream_queue::UniStreamQueue;
use crate::{
    Command, ControlMessage, DataStreamId, Direction, Error, Event, MoQPublishError, RequestId,
    ResetStreamErrorCode, SessionCloseErrorCode, Setup, StreamId, Timed, TrackData, TrackNamespace,
    TransportAction, TransportInput, Version,
};

/// Which side of the connection a session is on.
///
/// It matters little: both sides can publish and subscribe. Only a client sends PATH and AUTHORITY,
/// and only a server can send its peer to another URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    /// The side that has opened the connection.
    Client,
    /// The side that has accepted the connection.
    Server,
}

impl Role {
    /// The first Request ID of this side. All others have the same parity.
    fn first_request_id(self) -> u64 {
        match self {
            Role::Client => 0,
            Role::Server => 1,
        }
    }

    fn peer(self) -> Self {
        match self {
            Role::Client => Role::Server,
            Role::Server => Role::Client,
        }
    }
}

/// What carries the session.
///
/// Only native QUIC needs PATH and AUTHORITY in the SETUP. WebTransport has them in its own
/// request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransportType {
    /// Native QUIC.
    Quic,
    /// WebTransport, over HTTP/3.
    WebTransport,
}

/// The limits and timeouts of a session.
///
/// The defaults fit most applications. A limit exists for everything that a peer could make grow.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::MoQSettings;
///
/// let mut settings = MoQSettings::default();
/// settings.setup_timeout = Duration::from_secs(10);
/// settings.events.stats = true;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoQSettings {
    /// How much data may wait in the session.
    pub buffering_thresholds: BufferingThresholds,
    /// Which optional events the session reports.
    pub events: EventSettings,
    /// How long the SETUPs of both sides may take. The default is 5 seconds.
    pub setup_timeout: Duration,
    /// How long a draining session waits, after its last request, for the peer to receive
    /// everything. The default is 2 seconds.
    pub drain_flush_timeout: Duration,
    /// How long data waits for the message that says which track it belongs to. The default is 2
    /// seconds.
    pub unknown_alias_timeout: Duration,
    /// How many streams with objects may stay open although the application does not take their
    /// data, because it has paused the subscription or has not answered the PUBLISH. The default is
    /// 256.
    ///
    /// They count for all requests together, because the peer may open only so many streams in all.
    /// This number has to be well below that one. If there are more, the oldest ones are given up,
    /// once they have waited for [`unread_stream_timeout`](Self::unread_stream_timeout).
    pub max_unread_streams: usize,
    /// How long a stream has to wait unread before it can be given up. The default is 2 seconds.
    /// See [`max_unread_streams`](Self::max_unread_streams).
    pub unread_stream_timeout: Duration,
    /// How long to wait for streams that are missing after a PUBLISH_DONE. The default is 2
    /// seconds.
    ///
    /// As long as data comes in, on any stream, the missing ones may be behind it, so only the time
    /// after that counts. If the track has a longer delivery timeout, that one applies.
    pub publish_done_stream_count_timeout: Duration,
    /// How long that wait may take in all, whatever comes in. The default is 30 seconds.
    pub max_publish_done_timeout: Duration,
    /// How long a joining FETCH of draft 18 waits for its subscription. The default is 2 seconds.
    pub joining_fetch_timeout: Duration,
    /// How many bytes the namespaces of one SUBSCRIBE_NAMESPACE may take, both those that the peer
    /// has reported and the reports that the peer has not read yet. The default is 4 MiB. If there
    /// are more, the request ends.
    pub max_namespace_bytes: usize,
}

impl Default for MoQSettings {
    fn default() -> Self {
        Self {
            buffering_thresholds: BufferingThresholds::default(),
            events: EventSettings::default(),
            setup_timeout: Duration::from_secs(5),
            drain_flush_timeout: Duration::from_secs(2),
            unknown_alias_timeout: Duration::from_secs(2),
            max_unread_streams: 256,
            unread_stream_timeout: Duration::from_secs(2),
            publish_done_stream_count_timeout: Duration::from_secs(2),
            max_publish_done_timeout: Duration::from_secs(30),
            joining_fetch_timeout: Duration::from_secs(2),
            max_namespace_bytes: 4 << 20,
        }
    }
}

/// How many bytes may wait in a session.
///
/// Control messages do not count, and never wait behind data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BufferingThresholds {
    /// For one stream: bytes that the application has written, and the transport has not accepted
    /// yet. The default is 64 KiB.
    ///
    /// The stream is blocked at half of it, and the rest is a hard limit. Only a single item that
    /// is larger than half of it can exceed the limit.
    pub per_stream_send: usize,
    /// The same for all streams together. The default is 4 MiB. The second half is for the most
    /// important streams.
    pub per_session_send: usize,
    /// For one stream: bytes that have arrived, and the application has not read yet. The default
    /// is 256 KiB. When it is reached, the transport stops reading the stream.
    pub per_stream_receive: usize,
    /// The same for all streams together. The default is 16 MiB.
    pub per_session_receive: usize,
}

impl Default for BufferingThresholds {
    fn default() -> Self {
        Self {
            per_stream_send: 64 << 10,
            per_session_send: 4 << 20,
            per_stream_receive: 256 << 10,
            per_session_receive: 16 << 20,
        }
    }
}

/// Which optional events a session reports. All of them are off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventSettings {
    /// Reports [`Event::PublisherStats`], [`Event::SubscriberStats`] and [`Event::Buffered`].
    pub stats: bool,
    /// Reports [`Event::Delivered`].
    pub delivery: bool,
    /// Reports [`Event::Frame`].
    pub frames: bool,
}

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// One session with one peer, without any I/O.
///
/// It implements [`sansio::Protocol`], so import that trait to use it:
///
/// | | In | Out |
/// | --- | --- | --- |
/// | The transport | `handle_read` | `poll_write` |
/// | The application, objects | `handle_write` | `poll_read` |
/// | The application, requests and answers | `handle_event` | `poll_event` |
/// | The time | `handle_timeout` | `poll_timeout` |
///
/// After anything has gone in, call all `poll_` methods until they return `None`. The [crate
/// documentation](crate#two-sessions-in-memory) has a complete example.
///
/// [`at`](Self::at) gives the requests and the data as methods, so that you need not write a
/// [`Command`] or a [`TrackData`] yourself.
///
/// # Errors
///
/// What the peer does wrong is never an error: the session answers it, or closes. `handle_read`,
/// `handle_timeout` and `close` never fail. `handle_write` and `handle_event` fail if the call was
/// wrong, or came too late. Nothing has changed then.
///
/// # The end
///
/// `close` ends the session normally. The last event is always [`Event::Closed`], and there is
/// nothing more to do after it. A session that is dropped sends nothing.
#[derive(Debug)]
pub struct MoQSession {
    /// The latest time that we were given.
    now: Instant,
    version: Version,
    role: Role,
    transport_type: TransportType,
    settings: MoQSettings,

    actions: VecDeque<Timed<TransportAction>>,
    data: VecDeque<QueuedData>,
    events: EventQueue,
    /// `Event::Closed`, which waits for all the others and for the data.
    closing: Option<Timed<Event>>,
    closed: bool,
    timers: Timers,

    /// Of the streams that we open.
    next_stream_id: u64,
    uni_credit: u64,
    bidi_credit: u64,
    max_datagram_size: Option<usize>,
    /// `None`: it waits for credit, and `control_messages` with it.
    control_stream: Option<StreamId>,
    /// Our SETUP, and maybe a GOAWAY.
    control_messages: Vec<Bytes>,
    peer_control_stream: Option<StreamId>,
    peer_setup_received: bool,

    peer_streams: HashMap<StreamId, PeerStream>,
    early_streams: EarlyStreams,
    egress: EgressAckTracker,

    /// On the wire.
    next_request_id: u64,
    peer_request_ids: PeerRequestIds,
    /// The name of the next incoming request, for the application.
    next_peer_request: u64,

    requests: BTreeMap<RequestId, Request>,
    /// Updates that wait for an answer, and their requests.
    updates: HashMap<RequestId, RequestId>,
    request_streams: HashMap<StreamId, RequestId>,
    /// Of the peer. They wait for a subscription.
    joining_fetches: Vec<StreamId>,
    /// Requests of ours that wait for credit.
    waiting_requests: VecDeque<RequestId>,
    /// On each request.
    max_request_updates: usize,
    /// 0: no limit.
    peer_max_request_updates: u64,
    /// In the filters of each request. 0: there may be none.
    max_filter_ranges: usize,
    peer_max_filter_ranges: u64,

    // Data that we send.
    next_track_alias: u64,
    data_streams: HashMap<StreamId, (RequestId, DataStreamId)>,
    /// They wait for credit.
    waiting_streams: UniStreamQueue,
    /// Of all data streams: accepted from the application, but not yet by the
    /// transport.
    unsent_bytes: UnsentBytes,
    send_room: SendRoom,
    /// The application has not polled the event that says so.
    cancelled_streams: HashSet<(RequestId, DataStreamId)>,

    // Data that we receive.
    next_data_stream_id: u64,
    /// By the Request ID in their FETCH_HEADER.
    expected_fetches: HashMap<u64, ExpectedFetch>,
    aliases: TrackAliases,
    /// Nobody can take their data yet. In the order in which they came.
    held_streams: Vec<StreamId>,
    /// When the last data came, on a stream or in a datagram.
    last_data: Instant,
    held_datagrams: HeldDatagrams,
    /// Not taken by the application yet.
    received_bytes: usize,
    /// We stopped reading them.
    paused_streams: BTreeSet<StreamId>,
    /// Open streams with data that nobody takes now, and since when.
    unread_streams: BTreeSet<(Instant, StreamId)>,
    /// The application does not take their data now. They may have ended.
    paused_requests: BTreeMap<RequestId, PausedData>,
    /// `Event::Buffered` has said so.
    receive_is_full: bool,

    draining: bool,
    goaway_sent: bool,
    goaway_received: bool,
}

/// Fails to compile if `MoQSession` cannot move to another thread.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<MoQSession>();
};

impl MoQSession {
    /// Creates a session. Call this when the connection is there, so that the version is known.
    ///
    /// The session opens its control stream and sends `setup` as soon as it has got
    /// [`TransportInput::UniStreamCredit`]. Requests can be made at once: they do not wait for the
    /// SETUP of the peer.
    ///
    /// `None` has a meaning of its own in some options of `setup`: see [`Setup`].
    ///
    /// # Errors
    ///
    /// Fails if `setup` has something that this side must not send:
    ///
    /// - `path` or `authority`, unless this is a client over native QUIC, or if they do not have
    ///   the form that a URI needs.
    /// - `auth_tokens` that are not [`AuthToken::UseValue`](crate::AuthToken::UseValue).
    /// - `max_auth_token_cache_size` above 0, which is not supported yet.
    /// - `max_request_updates` of 0.
    pub fn new(
        now: Instant,
        version: Version,
        role: Role,
        transport_type: TransportType,
        setup: Setup,
        settings: MoQSettings,
    ) -> Result<Self, Error> {
        let setup = setup::check_our_setup(role, transport_type, setup)?;
        let max_request_updates = setup.max_request_updates.unwrap_or(u64::MAX);
        let max_filter_ranges = setup.max_filter_ranges.unwrap_or(0);
        let mut session = Self {
            now,
            version,
            role,
            transport_type,
            settings,
            actions: VecDeque::new(),
            data: VecDeque::new(),
            events: EventQueue::default(),
            closing: None,
            closed: false,
            timers: Timers::default(),
            next_stream_id: 0,
            uni_credit: 0,
            bidi_credit: 0,
            max_datagram_size: None,
            control_stream: None,
            control_messages: Vec::new(),
            peer_control_stream: None,
            peer_setup_received: false,
            peer_streams: HashMap::new(),
            early_streams: EarlyStreams::default(),
            egress: EgressAckTracker::default(),
            next_request_id: role.first_request_id(),
            peer_request_ids: PeerRequestIds::new(role.peer().first_request_id()),
            next_peer_request: 0,
            requests: BTreeMap::new(),
            updates: HashMap::new(),
            request_streams: HashMap::new(),
            joining_fetches: Vec::new(),
            waiting_requests: VecDeque::new(),
            max_request_updates: usize::try_from(max_request_updates).unwrap_or(usize::MAX),
            peer_max_request_updates: 0,
            max_filter_ranges: usize::try_from(max_filter_ranges).unwrap_or(usize::MAX),
            peer_max_filter_ranges: 0,
            next_track_alias: 0,
            data_streams: HashMap::new(),
            waiting_streams: UniStreamQueue::default(),
            unsent_bytes: UnsentBytes::default(),
            send_room: SendRoom::default(),
            cancelled_streams: HashSet::new(),
            next_data_stream_id: 0,
            expected_fetches: HashMap::new(),
            aliases: TrackAliases::default(),
            held_streams: Vec::new(),
            last_data: now,
            held_datagrams: HeldDatagrams::default(),
            received_bytes: 0,
            paused_streams: BTreeSet::new(),
            unread_streams: BTreeSet::new(),
            paused_requests: BTreeMap::new(),
            receive_is_full: false,
            draining: false,
            goaway_sent: false,
            goaway_received: false,
        };
        let setup = session.encode(StreamContext::None, Frame::Setup(setup))?;
        session.control_messages.push(setup);
        session.arm(TimerId::Setup, settings.setup_timeout);
        Ok(session)
    }

    /// Returns the version that the session speaks.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the side that the session is on.
    pub fn role(&self) -> Role {
        self.role
    }

    /// Returns `true` if the session has ended.
    ///
    /// Nothing more goes in. Events and data may still wait to be polled, with [`Event::Closed`]
    /// behind them.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns the namespace of a request about namespaces, or `None` if there is no such request.
    ///
    /// For a SUBSCRIBE_NAMESPACE or a SUBSCRIBE_TRACKS, this is the prefix that `Namespace`,
    /// `NamespaceDone` and `PublishBlocked` are relative to. A REQUEST_UPDATE can change it.
    pub fn track_namespace_prefix(&self, request_id: RequestId) -> Option<&TrackNamespace> {
        self.namespace_prefix(request_id)
    }

    /// What the session still remembers of its requests. For tests: nothing may
    /// be left when all have ended.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        let mut leftovers = vec![
            ("requests", self.requests.len()),
            ("updates", self.updates.len()),
            ("request streams", self.request_streams.len()),
            ("waiting requests", self.waiting_requests.len()),
            ("data streams", self.data_streams.len()),
            ("waiting streams", self.waiting_streams.len()),
            ("streams that wait for room", self.send_room.waiting.len()),
            ("privileged streams", self.send_room.leftovers()),
            ("unsent bytes", self.unsent_bytes.total()),
            ("cancelled streams", self.cancelled_streams.len()),
            ("aliases", self.aliases.len()),
            ("held streams", self.held_streams.len()),
            ("expected FETCHes", self.expected_fetches.len()),
            ("joining FETCHes", self.joining_fetches.len()),
            ("received bytes", self.received_bytes),
            ("paused streams", self.paused_streams.len()),
            ("unread streams", self.unread_streams.len()),
            ("paused requests", self.paused_requests.len()),
        ];
        leftovers.retain(|(_, count)| *count > 0);
        leftovers
    }

    #[cfg(test)]
    pub(crate) fn buffered_bytes(&self) -> (usize, usize) {
        (self.unsent_bytes.total(), self.received_bytes)
    }

    #[cfg(test)]
    pub(crate) fn held_datagram_bytes(&self) -> usize {
        self.held_datagrams.bytes()
    }

    /// Adds up again what the session counts as it goes.
    #[cfg(test)]
    pub(crate) fn check_counters(&self) {
        self.check_received_bytes();
        self.check_unsent_bytes();
        assert!(self.early_streams.is_consistent());
    }

    // --- Output

    /// Nothing goes out behind CloseSession.
    fn act(&mut self, action: TransportAction) {
        if !self.closed {
            self.actions.push_back(Timed::new(self.now, action));
        }
    }

    fn emit(&mut self, event: Event) {
        self.events.push(Timed::new(self.now, event));
    }

    /// The buffers have reached a limit, or are empty enough again.
    fn emit_buffered(&mut self) {
        if self.settings.events.stats && !self.closed {
            let event = Event::Buffered {
                send: self.unsent_bytes.total(),
                receive: self.received_bytes,
            };
            self.events.push_optional(Timed::new(self.now, event));
        }
    }

    fn emit_frame(&mut self, direction: Direction, stream_id: StreamId, message: &Bytes) {
        if self.settings.events.frames {
            let event = Event::Frame {
                direction,
                stream_id,
                message: message.clone(),
            };
            self.events.push_optional(Timed::new(self.now, event));
        }
    }

    fn encode(&self, context: StreamContext, frame: Frame) -> Result<Bytes, Error> {
        let mut message = BytesMut::new();
        write_frame(&mut message, self.version, context, frame)?;
        Ok(message.freeze())
    }

    /// Sends one control message, on the control stream or a request stream.
    fn send_message(&mut self, stream_id: StreamId, message: Bytes, fin: bool) {
        self.emit_frame(Direction::Sent, stream_id, &message);
        self.act(TransportAction::WriteStreamData {
            stream_id,
            data: message,
            fin,
        });
        if fin {
            self.track_egress(stream_id, None);
        }
    }

    fn arm(&mut self, id: TimerId, after: Duration) {
        self.timers.arm(id, self.now.checked_add(after));
    }

    /// We have waited since `since` for streams that have to come, and the timer has expired.
    /// They may still be on their way, behind other data or because we do not read. `None`: it
    /// was long enough.
    fn more_time(&self, since: Instant) -> Option<Duration> {
        let limits = self.settings;
        let busy = if self.paused_streams.is_empty() {
            self.last_data
        } else {
            self.now
        };
        let quiet = self.now.saturating_duration_since(busy);
        let waited = self.now.saturating_duration_since(since);
        let more = limits
            .publish_done_stream_count_timeout
            .saturating_sub(quiet)
            .min(limits.max_publish_done_timeout.saturating_sub(waited));
        (!more.is_zero()).then_some(more)
    }

    // --- The end

    fn close_with(&mut self, code: SessionCloseErrorCode, reason: impl Into<String>) {
        if !self.closed {
            let reason = reason.into();
            log::debug!("closing the session with {code:?}: {reason}");
            self.act(TransportAction::CloseSession { code, reason });
            self.end(code, false);
        }
    }

    /// The peer broke a rule.
    fn violation(&mut self, reason: &'static str) {
        self.close_with(SessionCloseErrorCode::PROTOCOL_VIOLATION, reason);
    }

    fn close_on(&mut self, error: ParseError) {
        match error.or_too_short() {
            ParseError::Invalid { code, reason } => self.close_with(code, reason),
            ParseError::Underflow => {} // Not after `or_too_short`.
        }
    }

    /// Nothing comes after this but the events and the data that wait already.
    fn end(&mut self, code: SessionCloseErrorCode, by_peer: bool) {
        self.closed = true;
        let request_ids: Vec<_> = self.requests.keys().copied().collect();
        for request_id in request_ids {
            let code = ResetStreamErrorCode::SESSION_CLOSED;
            self.on_request_failed(request_id, code, "the session has ended");
        }
        self.resume_all_requests();
        self.timers = Timers::default();
        self.control_messages.clear();
        self.joining_fetches.clear();
        self.drop_held_streams();
        self.peer_streams.clear();
        self.early_streams = EarlyStreams::default();
        self.held_datagrams = HeldDatagrams::default();
        self.paused_streams.clear();
        self.unread_streams.clear();
        self.egress = EgressAckTracker::default();
        self.unsent_bytes = UnsentBytes::default();
        self.send_room = SendRoom::default();
        self.closing = Some(Timed::new(self.now, Event::Closed { code, by_peer }));
    }

    // --- Commands

    fn on_control(&mut self, request_id: RequestId, message: ControlMessage) -> Result<(), Error> {
        match message {
            ControlMessage::Subscribe(subscribe) => self.subscribe(request_id, subscribe),
            ControlMessage::Publish(publish) => self.publish(request_id, publish),
            ControlMessage::Fetch(fetch) => self.fetch(request_id, fetch),
            ControlMessage::TrackStatus(status) => self.track_status(request_id, status),
            ControlMessage::PublishNamespace(publish_namespace) => {
                self.publish_namespace(request_id, publish_namespace)
            }
            ControlMessage::SubscribeNamespace(subscribe_namespace) => {
                self.subscribe_namespace(request_id, subscribe_namespace)
            }
            ControlMessage::SubscribeTracks(subscribe_tracks) => {
                self.subscribe_tracks(request_id, subscribe_tracks)
            }
            ControlMessage::RequestUpdate(update) => self.request_update(request_id, update),
            ControlMessage::SubscribeOk(ok) => self.subscribe_ok(request_id, ok),
            ControlMessage::PublishOk(ok) => self.publish_ok(request_id, ok),
            ControlMessage::FetchOk(ok) => self.fetch_ok(request_id, ok),
            ControlMessage::TrackStatusOk(ok) => self.track_status_ok(request_id, ok),
            ControlMessage::PublishNamespaceOk(ok) => self.publish_namespace_ok(request_id, ok),
            ControlMessage::SubscribeNamespaceOk(ok) => self.subscribe_namespace_ok(request_id, ok),
            ControlMessage::SubscribeTracksOk(ok) => self.subscribe_tracks_ok(request_id, ok),
            ControlMessage::Namespace(namespace) => self.namespace(request_id, namespace),
            ControlMessage::NamespaceDone(done) => self.namespace_done(request_id, done),
            ControlMessage::PublishBlocked(blocked) => self.publish_blocked(request_id, blocked),
            ControlMessage::RequestUpdateOk(ok) => self.answer_request_update(request_id, Ok(ok)),
            ControlMessage::RequestError(error) => self.request_error(request_id, error),
            ControlMessage::PublishStateNotify(notify) => {
                self.publish_state_notify(request_id, notify)
            }
            ControlMessage::Goaway(goaway) => self.request_goaway(request_id, goaway),
        }
    }

    fn check_open(&self, request_id: RequestId) -> Result<(), Error> {
        if self.requests.contains_key(&request_id) || self.updates.contains_key(&request_id) {
            Ok(())
        } else {
            Err(Error::UnknownId)
        }
    }
}

impl sansio::Protocol<Timed<TransportInput>, Timed<TrackData>, Timed<Command>> for MoQSession {
    type Rout = Timed<TrackData>;
    type Wout = Timed<TransportAction>;
    type Eout = Timed<Event>;
    type Error = Error;
    type Time = Instant;

    /// From the transport. Never an `Err`.
    fn handle_read(&mut self, input: Timed<TransportInput>) -> Result<(), Error> {
        self.now = self.now.max(input.now);
        if self.closed {
            return Ok(());
        }
        match input.message {
            TransportInput::NewUniStream { stream_id } => self.on_new_uni_stream(stream_id),
            TransportInput::NewBidiStream { stream_id } => self.on_new_bidi_stream(stream_id),
            TransportInput::StreamData {
                stream_id,
                data,
                fin,
            } => self.on_stream_data(stream_id, data, fin),
            TransportInput::ResetStream { stream_id, code } => {
                self.on_reset_stream(stream_id, code)
            }
            TransportInput::StopSending { stream_id, code } => {
                self.on_stop_sending(stream_id, code)
            }
            TransportInput::Datagram(data) => {
                self.last_data = self.now;
                self.on_datagram(&data);
            }
            TransportInput::UniStreamCredit { additional } => {
                self.uni_credit = self.uni_credit.saturating_add(additional);
                self.open_control_stream();
                self.open_waiting_streams();
            }
            TransportInput::BidiStreamCredit { additional } => {
                self.bidi_credit = self.bidi_credit.saturating_add(additional);
                self.open_request_streams();
            }
            TransportInput::MaxDatagramSize(size) => self.max_datagram_size = size,
            TransportInput::Finished { stream_id } => {
                self.on_finished(stream_id);
                self.check_for_close_on_drain();
            }
            TransportInput::Written { stream_id, total } => self.on_written(stream_id, total),
            TransportInput::SessionEnd { code } => {
                self.actions.clear(); // Nobody can carry them out.
                let by_peer = code.is_some();
                self.end(
                    code.unwrap_or(SessionCloseErrorCode::INTERNAL_ERROR),
                    by_peer,
                );
            }
        }
        Ok(())
    }

    /// To the transport.
    fn poll_write(&mut self) -> Option<Timed<TransportAction>> {
        if std::mem::take(&mut self.send_room.may_open) {
            self.open_waiting_streams();
        }
        self.actions.pop_front()
    }

    /// Data plane, from the application.
    fn handle_write(&mut self, data: Timed<TrackData>) -> Result<(), Error> {
        self.now = self.now.max(data.now);
        if self.closed {
            return Err(Error::Closed);
        }
        self.on_track_data(data.message)
    }

    /// Data plane, to the application.
    fn poll_read(&mut self) -> Option<Timed<TrackData>> {
        self.next_data()
    }

    /// Control plane, from the application.
    fn handle_event(&mut self, command: Timed<Command>) -> Result<(), Error> {
        self.now = self.now.max(command.now);
        if self.closed {
            return Err(Error::Closed);
        }
        match command.message {
            Command::Control {
                request_id,
                message,
            } => self.on_control(request_id, message),
            Command::Cancel { request_id, code } => self.cancel(request_id, code),
            Command::SubgroupComplete {
                request_id,
                data_stream_id,
                at,
            } => self.subgroup_complete(request_id, data_stream_id, at),
            Command::FlowControl { request_id, state } => self.flow_control(request_id, state),
            Command::Goaway(goaway) => self.goaway(goaway),
            Command::Drain => {
                self.drain();
                Ok(())
            }
            Command::Close { code, reason } => {
                self.close_with(code, reason);
                Ok(())
            }
        }
    }

    /// Control plane, to the application.
    fn poll_event(&mut self) -> Option<Timed<Event>> {
        let event = self.events.pop();
        if let Some(Event::DeliveryCancelled {
            request_id,
            data_stream_id,
            ..
        }) = event.as_ref().map(|event| &event.message)
        {
            // From now on, the application knows.
            self.cancelled_streams
                .remove(&(*request_id, *data_stream_id));
        }
        event.or_else(|| {
            if self.data.is_empty() {
                self.closing.take()
            } else {
                None // `Closed` is the last thing that the application sees.
            }
        })
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        while let Some(id) = self.timers.pop_expired(self.now) {
            match id {
                TimerId::Setup => self.close_with(
                    SessionCloseErrorCode::CONTROL_MESSAGE_TIMEOUT,
                    "the setup took too long",
                ),
                TimerId::Goaway(None) => self.on_goaway_timeout(),
                TimerId::Goaway(Some(id)) => self.on_request_goaway_timeout(id),
                TimerId::UnknownAlias(stream_id) => self.on_unknown_alias_timeout(stream_id),
                TimerId::UnreadStreams => self.give_up_unread_streams(),
                TimerId::PublishDoneStreamCount(id) => self.on_publish_done_timeout(id),
                TimerId::FetchData(id) => self.on_fetch_data_timeout(id),
                TimerId::JoiningFetch(stream_id) => self.on_joining_fetch_timeout(stream_id),
                TimerId::DataStream(request_id, data_stream_id) => {
                    self.on_data_stream_timeout(request_id, data_stream_id);
                }
                TimerId::Delivery(stream_id) => self.on_delivery_timeout(stream_id),
                TimerId::DrainFlush => self.close_with(SessionCloseErrorCode::NO_ERROR, ""),
            }
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.timers.next()
    }

    /// May be called again. What was written before is sent first.
    fn close(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        self.close_with(SessionCloseErrorCode::NO_ERROR, "");
        Ok(())
    }
}
