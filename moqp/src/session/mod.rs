//! One session with one peer: the state machine at the center of this crate.
//!
//! [`MoQSession`] consists of parts. Each has its own fields, which nobody else can change, and does
//! not know the others:
//!
//! - `context`: the time, the version, and the settings. All parts can read it.
//! - `output`: the only way out, for actions, events and timers. It also knows whether the session
//!   has ended.
//! - `stream_credit`: how many streams we may open.
//! - `control_streams`: both control streams, and how far the setup and the end are.
//! - `peer_streams`: streams of the peer that no other part has yet.
//! - `requests`: all requests, with the names that they have on the wire and for the application.
//!   The stream of a request is in `request_stream`.
//! - `send_streams`: the data that we send.
//! - `receive_streams`: the data that we receive.
//!
//! A part gets what it needs as arguments, and returns what has to happen elsewhere. The session
//! asks one part, and gives the answer to the next. This is in the other modules. Those with the
//! name of a message handle that message in both directions. The rest:
//!
//! - `setup` and `goaway`: how a session begins and ends.
//! - `streams`: which part gets what arrives on a stream, and the statistics.
//! - `bidi_stream_control`: what all requests have in common.
//! - `track_publisher` and `track_receive_state`: what the data of a track means for its request.
//! - `fill`: the fills of subscriptions.

pub(crate) mod bidi_stream_control;
mod context;
mod control_streams;
mod fetch;
mod fill;
mod goaway;
pub(crate) mod joining_fetch;
mod namespaces;
mod output;
pub(crate) mod peer_streams;
mod polling;
mod publish;
mod publish_namespace;
pub(crate) mod range_filters;
pub(crate) mod receive_streams;
pub(crate) mod request_stream;
mod request_update;
mod requests;
pub(crate) mod send_streams;
pub(crate) mod setup;
mod stream_credit;
pub(crate) mod streams;
mod subscribe;
mod subscribe_namespace;
mod subscribe_tracks;
#[cfg(test)]
mod test;
mod track_publisher;
mod track_receive_state;
mod track_status;

use std::time::{Duration, Instant};

use bytes::Bytes;

pub(crate) use self::bidi_stream_control::TrackSettings;
use self::context::Context;
use self::control_streams::ControlStreams;
use self::output::Output;
use self::peer_streams::PeerStreams;
use self::receive_streams::ReceiveStreams;
use self::request_stream::Finished;
use self::requests::Requests;
use self::send_streams::SendStreams;
use self::stream_credit::StreamCredit;
use crate::error::ParseError;
use crate::framer::{Frame, StreamContext};
use crate::setters::setters;
use crate::timers::TimerId;
use crate::{
    Command, ControlMessage, Direction, Error, Event, MoQPublishError, RequestId,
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
/// # Memory
///
/// So much can wait in one session at most, whatever the peer does. `P` is the longest piece of
/// data that the transport hands over, a few KiB.
///
/// | For | At most | With the defaults |
/// | --- | --- | --- |
/// | The session | [`per_session_receive`](BufferingThresholds::per_session_receive) of data to be read, and one item more for each open stream | 16 MiB |
/// | | When the connection has ended: [`per_session_receive_at_end`](BufferingThresholds::per_session_receive_at_end) instead. The transport had it before | 128 MiB |
/// | | [`per_session_send`](BufferingThresholds::per_session_send) of data to be sent | 4 MiB |
/// | | Events that the application has to see: 1,024 or 1 MiB, and then one more for each request | 1 MiB |
/// | | Optional events: 1,024 or 1 MiB. The oldest ones are dropped | 1 MiB |
/// | | Datagrams of tracks that are not known yet: 1 MiB | 1 MiB |
/// | Each data stream of the peer | The beginning of an object: twice [`max_object_properties`](Self::max_object_properties) and `P` | 128 KiB and 2 `P` |
/// | Before the setup is complete | Streams that come too early, 100 at most. They take twice `per_session_receive` instead of once, and twice `P` for each | 32 MiB |
/// | Each request, also a new one that waits because the application is behind with its events | Messages that have to wait before they are read: twice 16 KiB and `P` | 32 KiB and 2 `P` |
/// | | The one message that is under way: twice 64 KiB and `P`, instead of the above | 128 KiB and 2 `P` |
/// | | Messages that the peer does not take: 256 KiB, and then one answer for each update that it has sent before | 256 KiB |
/// | Each SUBSCRIBE_NAMESPACE | [`max_namespace_bytes`](Self::max_namespace_bytes) of namespaces | 4 MiB |
///
/// The transport says how many streams the peer may open, and the application how many requests of
/// its own it makes. So a peer that only begins things can reach 1,024 times the values for a
/// stream and for a request, if the transport allows 1,024 of each. Against peers that you do not
/// trust, allow fewer, and make `max_object_properties` smaller: real properties need some hundred
/// bytes. [`Event::Buffered`] reports how much of it is there.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::{EventSettings, MoQSettings};
///
/// let settings = MoQSettings::default()
///     .with_setup_timeout(Duration::from_secs(10))
///     .with_events(EventSettings::default().with_stats(true));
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
    /// How long the peer may take to send a request, once it has opened the stream for it. The default
    /// is 30 seconds. After that, the stream is reset, and the session goes on.
    ///
    /// Otherwise a peer could keep all streams for requests open without ever asking for anything.
    ///
    /// The time begins when the setup is complete. It stops if more of the request comes while the
    /// application is behind with its events, because the session does not read it then. When the
    /// session reads it again, **the whole time begins anew,** however much had passed. So a request
    /// can take longer than this, and only an application that takes its events keeps the peer to
    /// it.
    pub request_timeout: Duration,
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
    /// How many bytes the properties of one object may have, on a stream. The default is 64 KiB. If
    /// there are more, the session closes: the drafts set no limit, and have no other answer.
    ///
    /// They have to be complete before the object can go to the application. Until then, they wait
    /// beyond all other limits, on each open stream of the peer.
    pub max_object_properties: usize,
}

impl Default for MoQSettings {
    fn default() -> Self {
        Self {
            buffering_thresholds: BufferingThresholds::default(),
            events: EventSettings::default(),
            setup_timeout: Duration::from_secs(5),
            drain_flush_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(30),
            unknown_alias_timeout: Duration::from_secs(2),
            max_unread_streams: 256,
            unread_stream_timeout: Duration::from_secs(2),
            publish_done_stream_count_timeout: Duration::from_secs(2),
            max_publish_done_timeout: Duration::from_secs(30),
            joining_fetch_timeout: Duration::from_secs(2),
            max_namespace_bytes: 4 << 20,
            max_object_properties: 64 << 10,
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
    ///
    /// Streams of requests stop at 16 KiB already, if their messages have to wait.
    pub per_stream_receive: usize,
    /// The same for one request, with all its streams and datagrams. The default is 256 KiB.
    ///
    /// When it is reached, the transport stops reading the streams of the request until half of it
    /// has been read. Datagrams get lost, because nobody can hold them back.
    pub per_request_receive: usize,
    /// The same for the whole session. The default is 16 MiB.
    ///
    /// A stream with nothing waiting may always read. So each open stream can add one piece of
    /// data to what the limits allow.
    ///
    /// Nobody can hold back a stream that has ended. If the session is full, and a quarter of the
    /// limit or more is from ended streams of requests that are paused or full, the older half of it
    /// is thrown away, for the request that has the most. Its application never sees those streams.
    ///
    /// At the end of the connection, [`per_session_receive_at_end`](Self::per_session_receive_at_end)
    /// counts instead.
    pub per_session_receive: usize,
    /// The same when the connection has ended. The default is 128 MiB. If `per_session_receive` is
    /// more, that counts.
    ///
    /// Nobody can hold back the peer any more then, and the peer may know already that everything has
    /// arrived. So the session takes the rest of the objects from the transport, also of streams
    /// that it has stopped reading. Beyond this limit, it gives up such streams. For the application,
    /// that is as if the peer had reset them, and it may never see those that it has read nothing of.
    ///
    /// The transport has that data in any case, as much as the receive window of the connection
    /// allows. That is 128 MiB with the settings of `moqt`, so nothing gets lost with both defaults. If
    /// you choose a larger window, make this larger as well.
    ///
    /// This is for objects of subscriptions and FETCHes alone. Messages that have to wait, and
    /// streams that come before the setup, keep to their own limits at the end, too, and the rest is
    /// thrown away.
    pub per_session_receive_at_end: usize,
}

impl Default for BufferingThresholds {
    fn default() -> Self {
        Self {
            per_stream_send: 64 << 10,
            per_session_send: 4 << 20,
            per_stream_receive: 256 << 10,
            per_request_receive: 256 << 10,
            per_session_receive: 16 << 20,
            per_session_receive_at_end: 128 << 20,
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

setters! {
    MoQSettings {
        with_buffering_thresholds(buffering_thresholds: BufferingThresholds),
        with_events(events: EventSettings),
        with_setup_timeout(setup_timeout: Duration),
        with_drain_flush_timeout(drain_flush_timeout: Duration),
        with_request_timeout(request_timeout: Duration),
        with_unknown_alias_timeout(unknown_alias_timeout: Duration),
        with_max_unread_streams(max_unread_streams: usize),
        with_unread_stream_timeout(unread_stream_timeout: Duration),
        with_publish_done_stream_count_timeout(publish_done_stream_count_timeout: Duration),
        with_max_publish_done_timeout(max_publish_done_timeout: Duration),
        with_joining_fetch_timeout(joining_fetch_timeout: Duration),
        with_max_namespace_bytes(max_namespace_bytes: usize),
        with_max_object_properties(max_object_properties: usize),
    }
    BufferingThresholds {
        with_per_stream_send(per_stream_send: usize),
        with_per_session_send(per_session_send: usize),
        with_per_stream_receive(per_stream_receive: usize),
        with_per_request_receive(per_request_receive: usize),
        with_per_session_receive(per_session_receive: usize),
        with_per_session_receive_at_end(per_session_receive_at_end: usize),
    }
    EventSettings {
        with_stats(stats: bool),
        with_delivery(delivery: bool),
        with_frames(frames: bool),
    }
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
/// A host in which each request has an owner can also take the events and the data
/// [by request](Self#output-by-request).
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
    context: Context,
    output: Output,
    credit: StreamCredit,
    control: ControlStreams,
    peer_streams: PeerStreams,
    requests: Requests,
    send: SendStreams,
    receive: ReceiveStreams,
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
        let requests = Requests::new(role, &setup);
        let context = Context::new(now, version, role, transport_type, settings);
        let setup = context.encode(StreamContext::None, Frame::Setup(setup))?;
        let mut session = Self {
            context,
            output: Output::default(),
            credit: StreamCredit::default(),
            control: ControlStreams::new(setup),
            peer_streams: PeerStreams::default(),
            requests,
            send: SendStreams::default(),
            receive: ReceiveStreams::new(now, &settings.buffering_thresholds),
        };
        session.arm(TimerId::Setup, settings.setup_timeout);
        Ok(session)
    }

    /// Returns the version that the session speaks.
    pub fn version(&self) -> Version {
        self.context.version()
    }

    /// Returns the side that the session is on.
    pub fn role(&self) -> Role {
        self.context.role()
    }

    /// Returns `true` if the session has ended.
    ///
    /// Nothing more goes in. Events and data may still wait to be polled, with [`Event::Closed`]
    /// behind them.
    pub fn is_closed(&self) -> bool {
        self.output.is_closed()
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
        let mut leftovers = self.requests.leftovers();
        leftovers.extend(self.send.leftovers());
        leftovers.extend(self.receive.leftovers());
        leftovers.extend(self.output.leftovers());
        leftovers.retain(|(_, count)| *count > 0);
        leftovers
    }

    #[cfg(test)]
    pub(crate) fn buffered_bytes(&self) -> (usize, usize) {
        (self.send.unsent_bytes(), self.receive.received_bytes())
    }

    #[cfg(test)]
    pub(crate) fn held_datagram_bytes(&self) -> usize {
        self.receive.held_datagram_bytes()
    }

    /// Of our messages on this request stream. `None`: it belongs to no request.
    #[cfg(test)]
    pub(crate) fn unwritten_request_bytes(&self, stream_id: StreamId) -> Option<u64> {
        let request_id = self.requests.by_stream(stream_id)?;
        let request = self.requests.get(request_id)?;
        Some(request.stream.unwritten())
    }

    /// A low limit, which is reached often.
    #[cfg(test)]
    pub(crate) fn set_max_unwritten_request_bytes(&mut self, max: u64) {
        self.context.set_max_unwritten_request_bytes(max);
    }

    /// That the application needs, and has not taken.
    #[cfg(test)]
    pub(crate) fn waiting_events(&self) -> usize {
        self.output.waiting_events()
    }

    #[cfg(test)]
    pub(crate) fn set_max_events(&mut self, max: usize) {
        self.output.set_max_events(max);
    }

    /// Adds up again what the session counts as it goes.
    #[cfg(test)]
    pub(crate) fn check_counters(&self) {
        self.send.check();
        self.receive.check();
        self.output.check();
        for (request_id, request) in self.requests.iter() {
            let selection = self.receive.selection(request_id);
            assert_eq!(selection, request.selection().as_ref(), "{request_id:?}");
            let stream_id = request.stream.stream_id();
            let is_early = stream_id.is_some_and(|id| self.peer_streams.is_early(id));
            request.stream.check(&self.context, is_early);
        }
        let reads_requests = self.control.is_setup_complete() && !self.output.is_closed();
        self.peer_streams.check(&self.context, !reads_requests);
        // Everything goes on that can, or ends in time.
        if reads_requests {
            let has_end = self
                .context
                .now()
                .checked_add(self.context.settings().request_timeout);
            let unread = self.peer_streams.expected_requests();
            let unread: std::collections::BTreeSet<_> =
                unread.filter(|_| has_end.is_some()).collect();
            let timers = self.output.timers().filter_map(|id| match id {
                TimerId::Request(stream_id @ StreamId::Peer(_)) => Some(stream_id),
                _ => None,
            });
            assert_eq!(timers.collect::<std::collections::BTreeSet<_>>(), unread);
            assert!(!self.may_admit_request() || !self.peer_streams.has_early());
            for request_id in self.requests.held() {
                assert!(self.must_wait_for_events(*request_id), "{request_id:?}");
            }
        }
        // What `Event::Buffered` says.
        assert_eq!(self.output.buffered(), self.buffered_bytes());
    }

    // --- Output

    /// A control or request stream has our FIN.
    fn track_finished(&mut self, finished: Finished) {
        if let Some(stream_id) = finished {
            self.send
                .on_other_finished(&self.context, &mut self.output, stream_id);
        }
    }

    fn on_written(&mut self, stream_id: StreamId, total: u64) {
        if let Some(request_id) = self.requests.by_stream(stream_id) {
            return self.on_request_written(request_id, stream_id, total);
        }
        let (context, output) = (&self.context, &mut self.output);
        let ended = self.send.on_written(context, output, stream_id, total);
        self.on_data_stream_sent(ended);
    }

    fn on_delivery_timeout(&mut self, stream_id: StreamId) {
        self.send
            .on_delivery_timeout(&self.context, &mut self.output, stream_id);
        self.check_for_close_on_drain();
    }

    fn act(&mut self, action: TransportAction) {
        self.output.act(&self.context, action);
    }

    fn emit(&mut self, event: Event) {
        self.output.emit(&self.context, event);
    }

    /// The answer to an update of ours. It belongs to the request that the update is for.
    fn emit_update_answer(
        &mut self,
        request_id: RequestId,
        update_id: RequestId,
        answer: ControlMessage,
    ) {
        let event = Event::Control {
            request_id: update_id,
            message: answer,
        };
        self.output.emit_to(&self.context, request_id, event);
    }

    fn emit_frame(&mut self, direction: Direction, stream_id: StreamId, message: &Bytes) {
        self.output
            .emit_frame(&self.context, direction, stream_id, message);
    }

    fn encode(&self, context: StreamContext, frame: Frame) -> Result<Bytes, Error> {
        self.context.encode(context, frame)
    }

    fn arm(&mut self, id: TimerId, after: Duration) {
        self.output.arm(&self.context, id, after);
    }

    // --- The end

    fn close_with(&mut self, code: SessionCloseErrorCode, reason: impl Into<String>) {
        if !self.output.is_closed() {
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
        self.output.end();
        for request_id in self.requests.ids() {
            let code = ResetStreamErrorCode::SESSION_CLOSED;
            self.on_request_failed(request_id, code, "the session has ended");
        }
        self.requests.end();
        self.receive.end(&self.context, &mut self.output);
        self.peer_streams = PeerStreams::default();
        self.send.end(&mut self.output);
        self.output.finish(&self.context, code, by_peer);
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
        if self.requests.is_in_use(request_id) {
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
        self.context.advance(input.now);
        if self.output.is_closed() {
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
                self.receive.on_data(&self.context);
                self.on_datagram(&data);
            }
            TransportInput::UniStreamCredit { additional } => {
                self.credit.add_uni(additional);
                self.open_control_stream();
                self.open_waiting_streams();
            }
            TransportInput::BidiStreamCredit { additional } => {
                self.credit.add_bidi(additional);
                self.open_request_streams();
            }
            TransportInput::MaxDatagramSize(size) => self.credit.set_max_datagram_size(size),
            TransportInput::Finished { stream_id } => {
                self.send
                    .on_finished(&self.context, &mut self.output, stream_id);
                self.check_for_close_on_drain();
            }
            TransportInput::Written { stream_id, total } => self.on_written(stream_id, total),
            TransportInput::SessionEnd { code } => {
                self.output.drop_actions();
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
        if self.send.take_may_open() {
            self.open_waiting_streams();
        }
        self.output.poll_action()
    }

    /// Data plane, from the application.
    fn handle_write(&mut self, data: Timed<TrackData>) -> Result<(), Error> {
        self.context.advance(data.now);
        if self.output.is_closed() {
            return Err(Error::Closed);
        }
        self.on_track_data(data.message)
    }

    /// Data plane, to the application.
    fn poll_read(&mut self) -> Option<Timed<TrackData>> {
        self.receive.next_data(&self.context, &mut self.output)
    }

    /// Control plane, from the application.
    fn handle_event(&mut self, command: Timed<Command>) -> Result<(), Error> {
        self.context.advance(command.now);
        if self.output.is_closed() {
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
            } => self.subgroup_complete((request_id, data_stream_id), at),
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
        let (request_id, event) = self.output.poll_event(!self.receive.has_data())?;
        self.on_event_taken(request_id, &event);
        Some(event)
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.context.advance(now);
        while let Some(id) = self.output.pop_expired(&self.context) {
            match id {
                TimerId::Setup => self.close_with(
                    SessionCloseErrorCode::CONTROL_MESSAGE_TIMEOUT,
                    "the setup took too long",
                ),
                TimerId::ControlStreamEnded => {
                    self.violation("a control stream has ended, and the session has not");
                }
                TimerId::Goaway(None) => self.on_goaway_timeout(),
                TimerId::Goaway(Some(id)) => self.on_request_goaway_timeout(id),
                TimerId::Request(stream_id) => {
                    self.cancel_request(stream_id, ResetStreamErrorCode::CANCELLED);
                }
                TimerId::UnknownAlias(stream_id) => {
                    let code = ResetStreamErrorCode::CANCELLED;
                    let (context, output) = (&self.context, &mut self.output);
                    self.receive
                        .stop_data_stream(context, output, stream_id, code);
                }
                TimerId::UnreadStreams => self.give_up_unread_streams(),
                TimerId::PublishDoneStreamCount(id) => self.on_publish_done_timeout(id),
                TimerId::FetchData(id) => self.on_fetch_data_timeout(id),
                TimerId::JoiningFetch(stream_id) => self.on_joining_fetch_timeout(stream_id),
                TimerId::DataStream(request_id, data_stream_id) => {
                    self.check_data_stream_deadline((request_id, data_stream_id));
                }
                TimerId::Delivery(stream_id) => self.on_delivery_timeout(stream_id),
                TimerId::DrainFlush => self.close_with(SessionCloseErrorCode::NO_ERROR, ""),
            }
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.output.next_timeout()
    }

    /// May be called again. What was written before is sent first.
    fn close(&mut self, now: Instant) -> Result<(), Error> {
        self.context.advance(now);
        self.close_with(SessionCloseErrorCode::NO_ERROR, "");
        Ok(())
    }
}
