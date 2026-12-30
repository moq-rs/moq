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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    Client,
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

/// What carries the session. Only native QUIC needs PATH and AUTHORITY:
/// WebTransport has them in its own request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransportType {
    Quic,
    WebTransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoQSettings {
    pub buffering_thresholds: BufferingThresholds,
    /// Turns optional events on.
    pub events: EventSettings,
    /// Until both SETUPs are through.
    pub setup_timeout: Duration,
    /// After the last request of a draining session: how long to wait until the
    /// peer has received everything.
    pub drain_flush_timeout: Duration,
    pub unknown_alias_timeout: Duration,
    /// Subgroup streams that stay open although the application does not take their data: it has
    /// paused the subscription, or has not answered the PUBLISH. They count for all requests
    /// together, because the peer may only open so many streams in all. This has to be well below
    /// that number. If there are more, the oldest ones are given up,
    pub max_unread_streams: usize,
    /// but only if they have waited for so long.
    pub unread_stream_timeout: Duration,
    /// After PUBLISH_DONE: how long to wait for data streams that are missing. As long as data
    /// comes, on any stream, theirs may be behind it, so only the time after that counts. It is
    /// longer if the track has a longer delivery timeout,
    pub publish_done_stream_count_timeout: Duration,
    /// but not longer than this.
    pub max_publish_done_timeout: Duration,
    /// Draft 18: how long a joining FETCH waits for its subscription.
    pub joining_fetch_timeout: Duration,
    /// Of one SUBSCRIBE_NAMESPACE: bytes of the namespaces that the peer has reported, with what
    /// it takes to keep them, and of the reports that the peer has not read. If there are more,
    /// the request ends.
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

/// Bytes. Starting values, to be measured. Control and request streams are
/// exempt, so they never wait behind data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BufferingThresholds {
    /// Accepted from the application but not yet by the transport. Streams are
    /// blocked at half of it, and the rest is a hard limit. One item that is larger
    /// than half of it can exceed it.
    pub per_stream_send: usize,
    /// The same for all streams together. The second half is for the most important
    /// ones.
    pub per_session_send: usize,
    /// Received but not yet taken by the application.
    pub per_stream_receive: usize,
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

/// Which optional events the session emits. All off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventSettings {
    pub stats: bool,
    pub delivery: bool,
    pub frames: bool,
}

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// One session with one peer, without I/O. It is a `sansio::Protocol`.
///
/// What the peer does wrong is never an `Err`: it closes the session. After
/// `Event::Closed` there is nothing more to do.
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
    /// Call it when the connection is there. The version is known by then, from
    /// ALPN or from the WebTransport protocol.
    ///
    /// Some options of `setup` have a meaning of their own here:
    ///
    /// - `moqt_implementation`: `None` sends the name and version of this
    ///   crate, an empty text sends nothing.
    /// - `max_request_updates`: `None` sends a limit of our own. 0, which would
    ///   be no limit, is an error.
    /// - `max_filter_ranges`: `None` sends a limit of our own. With 0, the peer cannot use range
    ///   filters.
    /// - `path`, `authority`: only from a client over QUIC.
    /// - `auth_tokens`: by value only.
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

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// The session has ended. Nothing more comes in, but events and data may still wait to be
    /// polled, with `Event::Closed` behind them.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// What `Namespace`, `NamespaceDone` and `PublishBlocked` of this request are relative to
    /// now, or the namespace of a PUBLISH_NAMESPACE. A REQUEST_UPDATE changes the prefix.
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
