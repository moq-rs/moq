mod goaway;
pub(crate) mod setup;
pub(crate) mod streams;

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use self::streams::{EarlyStreams, PeerStream};
use crate::egress_ack_tracker::EgressAckTracker;
use crate::error::ParseError;
use crate::event_queue::EventQueue;
use crate::moq_framer::{Frame, StreamContext, write_frame};
use crate::timers::{TimerId, Timers};
use crate::{
    Command, ControlMessage, Direction, Error, Event, MoQPublishError, SessionCloseErrorCode,
    Setup, StreamId, Timed, TrackData, TransportAction, TransportInput, Version,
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
    pub publish_done_stream_count_timeout: Duration,
}

impl Default for MoQSettings {
    fn default() -> Self {
        Self {
            buffering_thresholds: BufferingThresholds::default(),
            events: EventSettings::default(),
            setup_timeout: Duration::from_secs(5),
            drain_flush_timeout: Duration::from_secs(2),
            unknown_alias_timeout: Duration::from_secs(2),
            publish_done_stream_count_timeout: Duration::from_secs(2),
        }
    }
}

/// Bytes. Starting values, to be measured. Control and request streams are
/// exempt, so they never wait behind data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BufferingThresholds {
    /// Accepted from the application but not yet by the transport.
    pub per_stream_send: usize,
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
    data: VecDeque<Timed<TrackData>>,
    events: EventQueue,
    /// `Event::Closed`, which waits for all the others and for the data.
    closing: Option<Timed<Event>>,
    closed: bool,
    timers: Timers,

    /// Of the streams that we open.
    next_stream_id: u64,
    uni_credit: u64,
    /// `None`: it waits for credit, and `control_messages` with it.
    control_stream: Option<StreamId>,
    /// Our SETUP, and maybe a GOAWAY.
    control_messages: Vec<Bytes>,
    peer_control_stream: Option<StreamId>,
    peer_setup_received: bool,

    peer_streams: HashMap<StreamId, PeerStream>,
    early_streams: EarlyStreams,
    egress: EgressAckTracker,

    /// The smallest Request ID that we have not seen, nor any above it.
    next_peer_request_id: u64,
    /// The name of the next incoming request, for the application.
    next_peer_request: u64,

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
            control_stream: None,
            control_messages: Vec::new(),
            peer_control_stream: None,
            peer_setup_received: false,
            peer_streams: HashMap::new(),
            early_streams: EarlyStreams::default(),
            egress: EgressAckTracker::default(),
            next_peer_request_id: role.peer().first_request_id(),
            next_peer_request: 0,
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

    // --- Output

    fn act(&mut self, action: TransportAction) {
        self.actions.push_back(Timed::new(self.now, action));
    }

    fn emit(&mut self, event: Event) {
        self.events.push(Timed::new(self.now, event));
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
            self.egress.on_write(stream_id);
        }
    }

    fn arm(&mut self, id: TimerId, after: Duration) {
        self.timers.arm(id, self.now.checked_add(after));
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
        self.timers = Timers::default();
        self.control_messages.clear();
        self.peer_streams.clear();
        self.early_streams = EarlyStreams::default();
        self.egress = EgressAckTracker::default();
        self.closing = Some(Timed::new(self.now, Event::Closed { code, by_peer }));
    }

    // --- Commands

    fn on_control(&mut self, message: &ControlMessage) -> Result<(), Error> {
        if !message.is_request() {
            return Err(Error::UnknownId); // No request is open.
        }
        if self.draining || self.goaway_received {
            return Err(Error::Draining);
        }
        Err(Error::NotSupported("requests are not built yet"))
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
            TransportInput::ResetStream { stream_id, .. } => self.on_reset_stream(stream_id),
            TransportInput::StopSending { stream_id, .. } => self.on_stop_sending(stream_id),
            TransportInput::Datagram(data) => self.on_datagram(&data),
            TransportInput::UniStreamCredit { additional } => {
                self.uni_credit = self.uni_credit.saturating_add(additional);
                self.open_control_stream();
            }
            TransportInput::Finished { stream_id } => {
                self.egress.on_write_complete(stream_id);
                self.check_for_close_on_drain();
            }
            // Nothing that we send needs these yet.
            TransportInput::BidiStreamCredit { .. }
            | TransportInput::Written { .. }
            | TransportInput::MaxDatagramSize(_) => {}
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
        self.actions.pop_front()
    }

    /// Data plane, from the application.
    fn handle_write(&mut self, data: Timed<TrackData>) -> Result<(), Error> {
        self.now = self.now.max(data.now);
        Err(if self.closed {
            Error::Closed
        } else {
            Error::UnknownId // No request is open.
        })
    }

    /// Data plane, to the application.
    fn poll_read(&mut self) -> Option<Timed<TrackData>> {
        self.data.pop_front()
    }

    /// Control plane, from the application.
    fn handle_event(&mut self, command: Timed<Command>) -> Result<(), Error> {
        self.now = self.now.max(command.now);
        if self.closed {
            return Err(Error::Closed);
        }
        match command.message {
            Command::Control { message, .. } => self.on_control(&message),
            Command::Cancel { .. }
            | Command::SubgroupComplete { .. }
            | Command::FlowControl { .. } => Err(Error::UnknownId),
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
        self.events.pop().or_else(|| {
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
                TimerId::Goaway(Some(_)) => {} // Requests cannot send one yet.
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
