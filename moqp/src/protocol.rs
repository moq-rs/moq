//! What goes into a session, and what comes out of it.
//!
//! [`MoQSession`](crate::MoQSession) implements `sansio::Protocol`, and these are the messages of
//! that trait:
//!
//! | In | Out | Message |
//! | --- | --- | --- |
//! | `handle_read` | | [`TransportInput`], from the transport |
//! | | `poll_write` | [`TransportAction`], to the transport |
//! | `handle_write` | `poll_read` | [`TrackData`], the objects of the application |
//! | `handle_event` | | [`Command`], from the application |
//! | | `poll_event` | [`Event`], to the application |
//!
//! Each of them is [`Timed`].

use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use crate::message::{ControlMessage, Goaway, Setup};
use crate::object::{DataStreamId, TrackItem};
use crate::stats::{Direction, MoQStatsEvent};
use crate::transport::{FlowControlState, StreamId};

/// Names a request, such as a subscription or a FETCH, between the session and the application.
///
/// This is not the Request ID on the wire, which only the session knows. The application chooses
/// the number of each request that it makes, and the session numbers those of the peer. The two
/// kinds never collide.
///
/// # Examples
///
/// ```
/// use moqp::RequestId;
///
/// let ours = RequestId::Local(7);
/// let theirs = RequestId::Peer(7);
/// assert_ne!(ours, theirs);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RequestId {
    /// A request that this side makes. The application picks the number, which must not be in use.
    Local(u64),
    /// A request that the peer has made. The session counts them, starting at 0.
    Peer(u64),
}

/// A message with the time that belongs to it.
///
/// The session never reads a clock. Everything that goes in says what time it is, and everything
/// that comes out says when it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Timed<T> {
    /// On the way in, the present. On the way out, the time when the session queued the message.
    ///
    /// Time never runs backwards in a session: an earlier time counts as the latest one so far.
    pub now: Instant,
    /// The message itself.
    pub message: T,
}

impl<T> Timed<T> {
    /// Puts a message and its time together.
    pub fn new(now: Instant, message: T) -> Self {
        Self { now, message }
    }
}

/// A piece of a track, on its way to or from the application: through `handle_write` if this side
/// publishes, and out of `poll_read` if it subscribes.
///
/// Everything that ends data is in line behind it, so there is nothing to wait for elsewhere.
///
/// A publisher may write as soon as it has sent its SUBSCRIBE_OK or FETCH_OK. For a PUBLISH, it may
/// write even before the answer, unless `forward` is off. How much each stream takes is up to
/// [`Event::FlowControl`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackData {
    /// The subscription or the FETCH.
    pub request_id: RequestId,
    /// The piece.
    pub item: TrackItem,
}

impl TrackData {
    /// Creates the message from its two parts.
    pub fn new(request_id: RequestId, item: TrackItem) -> Self {
        Self { request_id, item }
    }
}

/// What the application wants from the session. It goes in with `handle_event`.
///
/// If a command is refused, `handle_event` returns an [`Error`](crate::Error), and nothing has
/// changed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // As `ControlMessage`.
pub enum Command {
    /// Sends a message on the stream of a request.
    ///
    /// A request opens that stream, and needs a new [`RequestId::Local`]. An answer goes to the ID
    /// with which the request has come. [`ReplyContext`](crate::request::ReplyContext) makes sure
    /// that the answer fits, and [`MoQSession::at`](crate::MoQSession::at) spares you from writing
    /// the command.
    Control {
        /// The request that the message starts, answers, or belongs to.
        request_id: RequestId,
        /// The message.
        message: ControlMessage,
    },
    /// Ends a request that this side has made, or stops serving one of the peer.
    Cancel {
        /// The request.
        request_id: RequestId,
        /// The reason. `None` is a normal end, and is only for whoever serves a request about
        /// namespaces.
        code: Option<ResetStreamErrorCode>,
    },
    /// Says that the application has all objects of a subgroup, even if it has not written them all
    /// yet.
    ///
    /// The subgroup delivery timeout starts here. Without this command, it starts with
    /// [`TrackItem::EndOfSubgroup`]. So it is only for an application that keeps objects back while
    /// a stream is blocked.
    SubgroupComplete {
        /// The subscription.
        request_id: RequestId,
        /// The stream of the subgroup.
        data_stream_id: DataStreamId,
        /// When the last object was there.
        at: Instant,
    },
    /// Pauses or resumes the data of a subscription or a FETCH.
    ///
    /// While it is blocked, `poll_read` returns nothing of it, not even its end, and the transport
    /// stops reading its streams. A pause should be short, because the peer has only so many
    /// streams for all requests together: see
    /// [`MoQSettings::max_unread_streams`](crate::settings::MoQSettings::max_unread_streams).
    FlowControl {
        /// A request for which data comes in.
        request_id: RequestId,
        /// Whether to pause or to resume.
        state: FlowControlState,
    },
    /// Asks the peer to move the whole session elsewhere, and drains this one.
    ///
    /// If requests are still open after [`Goaway::timeout`], the session closes with
    /// [`GOAWAY_TIMEOUT`](SessionCloseErrorCode::GOAWAY_TIMEOUT).
    Goaway(Goaway),
    /// Refuses new requests, and closes the session when the open ones have ended.
    Drain,
    /// Closes the session at once.
    Close {
        /// The code for the peer. For example, a server that does not have the PATH of the client
        /// closes with [`INVALID_PATH`](SessionCloseErrorCode::INVALID_PATH).
        code: SessionCloseErrorCode,
        /// The reason, for people.
        reason: String,
    },
}

/// What the application has to know. It comes out of `poll_event`.
///
/// Some events are optional, and only come if [`EventSettings`](crate::settings::EventSettings)
/// turns them on. An application that does not poll them fast enough loses the oldest optional
/// ones, and never any of the others.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// The SETUP of the peer has arrived. Requests may follow.
    ///
    /// A server checks PATH, AUTHORITY and the tokens here. If it does not accept them, it answers
    /// with [`Command::Close`].
    Setup(Setup),
    /// A message has arrived on the stream of a request.
    ///
    /// If it is a request, it has a new [`RequestId::Peer`], and waits for an answer.
    /// [`dispatch`](crate::request::dispatch) hands it to a
    /// [`Publisher`](crate::request::Publisher) or a [`Subscriber`](crate::request::Subscriber).
    Control {
        /// The request that the message starts, answers, or belongs to.
        request_id: RequestId,
        /// The message.
        message: ControlMessage,
    },
    /// The peer has ended one of its requests, or does not serve one of ours any more.
    ///
    /// For a track that this side publishes, it also comes if an update of the subscription has
    /// failed, since that ends the subscription as well. If the request was about namespaces, all
    /// those that were reported on it are gone.
    Cancel {
        /// The request. Its ID is not valid any more.
        request_id: RequestId,
        /// The reason, or `None` for a normal end.
        code: Option<ResetStreamErrorCode>,
    },
    /// Whether a stream that this side publishes can take more.
    ///
    /// A new stream starts out blocked: wait for [`Unblocked`](FlowControlState::Unblocked) before
    /// writing large objects. Whoever writes to a blocked stream may get
    /// [`TooFarBehind`](crate::MoQPublishError::TooFarBehind). In that case the item was not taken,
    /// and can come again when the stream is not blocked any more.
    FlowControl {
        /// The subscription or the FETCH.
        request_id: RequestId,
        /// The stream, as the application has named it.
        data_stream_id: DataStreamId,
        /// Whether it is blocked now.
        state: FlowControlState,
    },
    /// A stream that this side publishes has ended early: a delivery timeout has passed, or the
    /// peer does not want it any more.
    ///
    /// It does not come for a stream that the application itself has ended.
    DeliveryCancelled {
        /// The subscription or the FETCH.
        request_id: RequestId,
        /// The stream. It takes nothing more.
        data_stream_id: DataStreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// The peer has acknowledged every byte of a stream that this side has sent.
    ///
    /// Optional, with [`EventSettings::delivery`](crate::settings::EventSettings::delivery). It can
    /// also come after the request has ended.
    Delivered {
        /// The subscription or the FETCH.
        request_id: RequestId,
        /// The stream.
        data_stream_id: DataStreamId,
        /// The time since the subgroup was complete, counted as for its delivery timeout.
        latency: Duration,
    },
    /// A report about a request for which this side is the publisher.
    ///
    /// Optional, with [`EventSettings::stats`](crate::settings::EventSettings::stats).
    PublisherStats {
        /// The request.
        request_id: RequestId,
        /// What has happened.
        event: MoQStatsEvent,
    },
    /// A report about a request for which this side is the subscriber.
    ///
    /// Optional, with [`EventSettings::stats`](crate::settings::EventSettings::stats).
    SubscriberStats {
        /// The request.
        request_id: RequestId,
        /// What has happened.
        event: MoQStatsEvent,
    },
    /// The session has reached one of the limits in
    /// [`BufferingThresholds`](crate::settings::BufferingThresholds), or has room again.
    ///
    /// Optional, with [`EventSettings::stats`](crate::settings::EventSettings::stats).
    Buffered {
        /// Bytes that the transport has not accepted yet.
        send: usize,
        /// Bytes that the application has not read yet.
        receive: usize,
        /// Bytes at the end of a stream that are only the beginning of an object, which comes from
        /// its properties. They hold nothing back, because only more data helps: see
        /// [`MoQSettings::max_object_properties`](crate::settings::MoQSettings::max_object_properties).
        undecoded: usize,
    },
    /// A control message has gone out or come in, as bytes. It may hold authorization tokens, so
    /// take care where you log it.
    ///
    /// Optional, with [`EventSettings::frames`](crate::settings::EventSettings::frames).
    Frame {
        /// Which way it went.
        direction: Direction,
        /// The stream that it was on.
        stream_id: StreamId,
        /// The encoded message.
        message: Bytes,
    },
    /// The application has polled too slowly, so optional events were thrown away.
    Lost {
        /// How many.
        count: u64,
    },
    /// The peer is going away. New requests are refused from now on, and those that are open should
    /// end soon.
    ///
    /// A new session can go to [`Goaway::new_session_uri`].
    Goaway(Goaway),
    /// The session has ended. This is always the last event, and it comes after all data was read.
    Closed {
        /// The reason. It is [`INTERNAL_ERROR`](SessionCloseErrorCode::INTERNAL_ERROR) if the
        /// connection was lost.
        code: SessionCloseErrorCode,
        /// Whether the peer has closed the session.
        by_peer: bool,
    },
}

/// What waits for the application, for a host that takes the output of each request apart. See
/// [`MoQSession::poll_ready`](crate::MoQSession::poll_ready).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Ready {
    /// A request of the peer, for [`poll_request`](crate::MoQSession::poll_request).
    Request,
    /// An event of the session, for
    /// [`poll_session_event`](crate::MoQSession::poll_session_event).
    SessionEvent,
    /// An event of this request, for
    /// [`poll_request_event`](crate::MoQSession::poll_request_event).
    Signal(RequestId),
    /// A REQUEST_UPDATE of this request, for
    /// [`poll_request_update`](crate::MoQSession::poll_request_update).
    Update(RequestId),
    /// Data of this request, for [`poll_request_data`](crate::MoQSession::poll_request_data).
    Data(RequestId),
}

/// The command that passes an event on to another session.
///
/// It has no catch-all arm, so a new event does not compile until somebody has
/// decided what a relay does with it. That keeps the two directions symmetric.
/// Data needs no such function: both directions use `TrackData`.
#[cfg(test)] // Until there is a relay.
pub(crate) fn matching_command(event: Event) -> Option<Command> {
    match event {
        Event::Control {
            request_id,
            message,
        } => Some(Command::Control {
            request_id,
            message,
        }),
        Event::Cancel { request_id, code } => Some(Command::Cancel { request_id, code }),
        Event::FlowControl {
            request_id, state, ..
        } => Some(Command::FlowControl { request_id, state }),
        Event::Goaway(goaway) => Some(Command::Goaway(goaway)),
        // It goes on as data, a `TrackItem::Reset`.
        Event::DeliveryCancelled { .. } => None,
        // About this session only.
        Event::Setup(_) | Event::Buffered { .. } | Event::Closed { .. } => None,
        // Reports.
        Event::Delivered { .. }
        | Event::PublisherStats { .. }
        | Event::SubscriberStats { .. }
        | Event::Frame { .. }
        | Event::Lost { .. } => None,
    }
}
