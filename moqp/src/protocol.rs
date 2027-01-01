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

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::{
    ControlMessage, DataStreamId, Goaway, MoQStatsEvent, RequestId, ResetStreamErrorCode,
    SessionCloseErrorCode, Setup, TrackItem,
};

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

/// Names a stream of the transport.
///
/// Each side numbers the streams that it opens. This is not the stream ID of QUIC, although a
/// transport may use the same numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum StreamId {
    /// A stream that this side opens. The session chooses the number, in
    /// [`TransportAction::CreateUniStream`] or [`TransportAction::CreateBidiStream`].
    Local(u64),
    /// A stream that the peer has opened. The transport chooses the number, in
    /// [`TransportInput::NewUniStream`] or [`TransportInput::NewBidiStream`].
    Peer(u64),
}

/// Something that has happened on the transport. It goes in with `handle_read`, in the order in
/// which it happened.
///
/// A session accepts all of it: `handle_read` never returns an error. When the peer breaks a rule,
/// the session closes instead.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportInput {
    // What the peer did.
    /// The peer has opened a unidirectional stream.
    NewUniStream {
        /// A new [`StreamId::Peer`].
        stream_id: StreamId,
    },
    /// The peer has opened a bidirectional stream.
    NewBidiStream {
        /// A new [`StreamId::Peer`].
        stream_id: StreamId,
    },
    /// Bytes have arrived on a stream. They may be cut anywhere.
    StreamData {
        /// The stream.
        stream_id: StreamId,
        /// The next bytes. They may be empty if `fin` is set.
        data: Bytes,
        /// Whether the stream ends after these bytes.
        fin: bool,
    },
    /// The peer has reset its side of a stream.
    ResetStream {
        /// The stream.
        stream_id: StreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// The peer does not want any more bytes of a stream.
    StopSending {
        /// The stream.
        stream_id: StreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// A datagram has arrived.
    Datagram(Bytes),

    // What the transport reports.
    /// The peer allows more unidirectional streams.
    ///
    /// The session opens none until it has credit, so its first action is to open its control
    /// stream once this has come in. Streams that find no credit wait inside the session, in the
    /// order of their priorities.
    UniStreamCredit {
        /// How many more than before.
        additional: u64,
    },
    /// The peer allows more bidirectional streams. Each request takes one.
    BidiStreamCredit {
        /// How many more than before.
        additional: u64,
    },
    /// The transport has accepted bytes of a stream that this side sends.
    ///
    /// This is required. The session hands over only a little of each stream at a time, and waits
    /// for this report before it continues. A request for which too much is waiting comes to an
    /// end.
    ///
    /// Report bytes when they leave the buffer of the adapter, not when they enter it. What waits
    /// in there can no longer time out, nor give way to something more important.
    Written {
        /// The stream.
        stream_id: StreamId,
        /// All bytes of the stream that were accepted so far, not only those since the last report.
        total: u64,
    },
    /// The peer has acknowledged a whole stream, including its end.
    ///
    /// A draining session waits for this before it closes. If the transport cannot tell, the
    /// session closes after
    /// [`MoQSettings::drain_flush_timeout`](crate::MoQSettings::drain_flush_timeout).
    Finished {
        /// The stream.
        stream_id: StreamId,
    },
    /// The size that a datagram may have now. `None`: the peer takes no datagrams. Until this comes
    /// in, all datagrams are dropped.
    MaxDatagramSize(Option<usize>),
    /// The connection has ended. Nothing may follow.
    SessionEnd {
        /// The code with which the peer has closed the session, or `None` if the connection was
        /// lost.
        code: Option<SessionCloseErrorCode>,
    },
}

/// Something that the transport should do. It comes out of `poll_write`, and has to be carried out
/// in order.
///
/// None of them has a result. What fails shows up later as a [`TransportInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportAction {
    /// Opens a unidirectional stream. There is always credit for it.
    CreateUniStream {
        /// A new [`StreamId::Local`].
        stream_id: StreamId,
        /// Its priority among all streams of the session.
        priority: SendPriority,
    },
    /// Opens a bidirectional stream. There is always credit for it.
    CreateBidiStream {
        /// A new [`StreamId::Local`].
        stream_id: StreamId,
        /// Its priority among all streams of the session.
        priority: SendPriority,
    },
    /// Sends bytes on a stream. Report them later with [`TransportInput::Written`].
    WriteStreamData {
        /// The stream.
        stream_id: StreamId,
        /// The next bytes. They may be empty if `fin` is set.
        data: Bytes,
        /// Whether the stream ends after these bytes.
        fin: bool,
    },
    /// Changes the priority of a stream that is open.
    SetPriority {
        /// The stream.
        stream_id: StreamId,
        /// Its new priority.
        priority: SendPriority,
    },
    /// Resets the sending side of a stream, and discards the bytes of it that still wait in the
    /// adapter.
    ResetStream {
        /// The stream.
        stream_id: StreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// Asks the peer to stop sending on a stream.
    StopSending {
        /// The stream.
        stream_id: StreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// Stops or resumes reading a stream. When nobody reads, the flow control of QUIC holds up the
    /// peer.
    ///
    /// This action can also follow a `poll_read`, which makes room, and not only an input.
    ///
    /// Do this before the next input. When the connection has ended, nobody can hold up the peer
    /// any more: then hand over what has arrived on all streams, also on those that are stopped, and
    /// [`SessionEnd`](TransportInput::SessionEnd) after it. Nothing else may come on a stream that is
    /// stopped, because the session keeps objects then, up to
    /// [`per_session_receive_at_end`](crate::BufferingThresholds::per_session_receive_at_end), and
    /// throws away all the rest.
    SetReadable {
        /// The stream.
        stream_id: StreamId,
        /// `true` to read, `false` to stop.
        enabled: bool,
    },
    /// Sends a datagram.
    SendDatagram(Bytes),
    /// Closes the connection. This is always the last action.
    CloseSession {
        /// The code for the peer.
        code: SessionCloseErrorCode,
        /// The reason, for people.
        reason: String,
    },
}

/// The priority of a stream that this side sends (section 5.1). The *smaller* one is sent first.
///
/// The order is only partial. [`partial_cmp`](PartialOrd::partial_cmp) returns `None` for streams
/// of two requests with equal priorities: the draft sets no order between them, and both should
/// make progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendPriority {
    /// The control stream, before everything else.
    Control,
    /// The stream of a request, before all data.
    Request,
    /// A stream with objects.
    Data {
        /// The Subscriber Priority, which counts first.
        subscriber: u8,
        /// The Publisher Priority, which counts if the one of the subscriber is equal.
        publisher: u8,
        /// The request that the stream belongs to.
        request: RequestId,
        /// The order among the streams of that request.
        rank: RankInRequest,
    },
}

/// The order of the streams of one request, if their priorities are equal.
///
/// It compares its fields from top to bottom. The smaller one is sent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct RankInRequest {
    /// Whether this is a fill whose group order differs from that of its subscription. Such a fill
    /// goes last.
    pub fill_in_other_order: bool,
    /// The Group ID, or `u64::MAX` minus the Group ID if the newest group goes first.
    pub group: u64,
    /// Whether the data belongs to the subscription itself. Within a group, a fill goes first.
    pub from_subscription: bool,
    /// The Subgroup ID.
    pub subgroup: u64,
}

impl RankInRequest {
    /// Creates a rank from its fields.
    pub const fn new(
        fill_in_other_order: bool,
        group: u64,
        from_subscription: bool,
        subgroup: u64,
    ) -> Self {
        Self {
            fill_in_other_order,
            group,
            from_subscription,
            subgroup,
        }
    }
}

impl PartialOrd for SendPriority {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        use SendPriority::*;
        match (self, other) {
            (
                Data {
                    subscriber: s1,
                    publisher: p1,
                    request: q1,
                    rank: r1,
                },
                Data {
                    subscriber: s2,
                    publisher: p2,
                    request: q2,
                    rank: r2,
                },
            ) => match (s1, p1).cmp(&(s2, p2)) {
                Ordering::Equal if q1 == q2 => Some(r1.cmp(r2)),
                Ordering::Equal => None,
                order => Some(order),
            },
            (Control, Control) | (Request, Request) => Some(Ordering::Equal),
            (Control, _) | (Request, Data { .. }) => Some(Ordering::Less),
            (_, Control) | (Data { .. }, Request) => Some(Ordering::Greater),
        }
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
    /// with which the request has come. [`ReplyContext`](crate::ReplyContext) makes sure that the
    /// answer fits, and [`MoQSession::at`](crate::MoQSession::at) spares you from writing the
    /// command.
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
    /// [`MoQSettings::max_unread_streams`](crate::MoQSettings::max_unread_streams).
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

/// Whether data can flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FlowControlState {
    /// No more for now.
    Blocked,
    /// There is room.
    Unblocked,
}

/// What the application has to know. It comes out of `poll_event`.
///
/// Some events are optional, and only come if [`EventSettings`](crate::EventSettings) turns them
/// on. An application that does not poll them fast enough loses the oldest optional ones, and never
/// any of the others.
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
    /// [`dispatch`](crate::dispatch) hands it to a [`Publisher`](crate::Publisher) or a
    /// [`Subscriber`](crate::Subscriber).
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
    /// Optional, with [`EventSettings::delivery`](crate::EventSettings::delivery). It can also come
    /// after the request has ended.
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
    /// Optional, with [`EventSettings::stats`](crate::EventSettings::stats).
    PublisherStats {
        /// The request.
        request_id: RequestId,
        /// What has happened.
        event: MoQStatsEvent,
    },
    /// A report about a request for which this side is the subscriber.
    ///
    /// Optional, with [`EventSettings::stats`](crate::EventSettings::stats).
    SubscriberStats {
        /// The request.
        request_id: RequestId,
        /// What has happened.
        event: MoQStatsEvent,
    },
    /// The session has reached one of the limits in
    /// [`BufferingThresholds`](crate::BufferingThresholds), or has room again.
    ///
    /// Optional, with [`EventSettings::stats`](crate::EventSettings::stats).
    Buffered {
        /// Bytes that the transport has not accepted yet.
        send: usize,
        /// Bytes that the application has not read yet.
        receive: usize,
        /// Bytes at the end of a stream that are only the beginning of an object, which comes from
        /// its properties. They hold nothing back, because only more data helps: see
        /// [`MoQSettings::max_object_properties`](crate::MoQSettings::max_object_properties).
        undecoded: usize,
    },
    /// A control message has gone out or come in, as bytes. It may hold authorization tokens, so
    /// take care where you log it.
    ///
    /// Optional, with [`EventSettings::frames`](crate::EventSettings::frames).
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

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Direction {
    /// From this side to the peer.
    Sent,
    /// From the peer to this side.
    Received,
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
