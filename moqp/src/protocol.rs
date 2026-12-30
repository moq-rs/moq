//! The messages of the `sansio::Protocol` that `MoQSession` implements. Data
//! goes through `handle_write` and `poll_read`, control through `handle_event`
//! and `poll_event`, the transport through `handle_read` and `poll_write`.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::{
    ControlMessage, DataStreamId, Goaway, MoQStatsEvent, RequestId, ResetStreamErrorCode,
    SessionCloseErrorCode, Setup, TrackItem,
};

/// Every message, in and out. The core never reads a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Timed<T> {
    /// In: the present, from the driver. Out: when the core queued the message.
    pub now: Instant,
    pub message: T,
}

impl<T> Timed<T> {
    pub fn new(now: Instant, message: T) -> Self {
        Self { now, message }
    }
}

/// A transport stream. The core names the ones it opens, the driver the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum StreamId {
    Local(u64),
    Peer(u64),
}

/// `Rin`: everything that comes from the transport, in one order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportInput {
    // What the peer did.
    NewUniStream {
        stream_id: StreamId,
    },
    NewBidiStream {
        stream_id: StreamId,
    },
    StreamData {
        stream_id: StreamId,
        data: Bytes,
        fin: bool,
    },
    ResetStream {
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    },
    StopSending {
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    },
    Datagram(Bytes),

    // What the transport reports.
    /// This many more streams can be created without failing.
    UniStreamCredit {
        additional: u64,
    },
    BidiStreamCredit {
        additional: u64,
    },
    /// Bytes of the stream that the transport has accepted so far. An adapter has
    /// to report this for data streams: the session hands over only a little of
    /// each at a time, and waits for it. It has to do so for request streams as
    /// well: if too much waits there, the request ends. Report bytes when they
    /// leave the buffer of the adapter, so that little waits where it can no
    /// longer time out.
    Written {
        stream_id: StreamId,
        total: u64,
    },
    /// Everything up to and including FIN was acknowledged.
    Finished {
        stream_id: StreamId,
    },
    MaxDatagramSize(Option<usize>),
    /// Always the last input.
    SessionEnd {
        code: Option<SessionCloseErrorCode>,
    },
}

/// `Wout`: transport actions. The driver runs them in order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportAction {
    CreateUniStream {
        stream_id: StreamId,
        priority: SendPriority,
    },
    CreateBidiStream {
        stream_id: StreamId,
        priority: SendPriority,
    },
    WriteStreamData {
        stream_id: StreamId,
        data: Bytes,
        fin: bool,
    },
    SetPriority {
        stream_id: StreamId,
        priority: SendPriority,
    },
    /// Also discards what the driver still buffers for the stream.
    ResetStream {
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    },
    StopSending {
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    },
    /// Stop or resume reading. QUIC flow control then holds the peer.
    /// May also come after a `poll_read`.
    SetReadable {
        stream_id: StreamId,
        enabled: bool,
    },
    SendDatagram(Bytes),
    CloseSession {
        code: SessionCloseErrorCode,
        reason: String,
    },
}

/// The order of 5.1. Smaller is sent first. `partial_cmp` returns `None` for two
/// requests with equal priorities: the draft sets no order, and both should make
/// progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SendPriority {
    Control,
    Request,
    Data {
        subscriber: u8,
        publisher: u8,
        request: RequestId,
        rank: RankInRequest,
    },
}

/// The order of one request's streams at equal priorities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct RankInRequest {
    /// A fill whose group order differs from its subscription goes last.
    pub fill_in_other_order: bool,
    /// The Group ID, or `u64::MAX - id` for descending order.
    pub group: u64,
    /// Within a group, fill data (`false`) goes first.
    pub from_subscription: bool,
    pub subgroup: u64,
}

impl RankInRequest {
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

/// `Win` and `Rout`: the data plane, to and from the application. Every
/// terminal for data is in line, behind the data that it ends.
///
/// Writing works on a PUBLISH before it is accepted, unless `forward` is off.
/// A new stream starts blocked. Wait for `FlowControlState::Unblocked`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackData {
    pub request_id: RequestId,
    pub item: TrackItem,
}

impl TrackData {
    pub fn new(request_id: RequestId, item: TrackItem) -> Self {
        Self { request_id, item }
    }
}

/// `Ein`: the control plane, from the application.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // As `ControlMessage`.
pub enum Command {
    /// A request, an answer, or a message on a request that is already open.
    Control {
        request_id: RequestId,
        message: ControlMessage,
    },
    /// Ends a request that we made, or stops serving one. `None` is a normal
    /// end by FIN, only for whoever serves a namespace request.
    Cancel {
        request_id: RequestId,
        code: Option<ResetStreamErrorCode>,
    },
    /// No more objects will join this subgroup. Sent at once, even if objects
    /// still wait outside the core: it starts the subgroup delivery timeout.
    SubgroupComplete {
        request_id: RequestId,
        data_stream_id: DataStreamId,
        at: Instant,
    },
    /// Whether the application takes more data of this subscription. While it is
    /// blocked, `poll_read` returns nothing of it, not even its end, and the
    /// transport stops reading its streams.
    FlowControl {
        request_id: RequestId,
        state: FlowControlState,
    },
    /// For the whole session. Drains it, and closes it with GOAWAY_TIMEOUT if
    /// requests are still open after the timeout.
    Goaway(Goaway),
    /// Refuse new requests, close when the open ones have ended.
    Drain,
    /// At once, with a reason of the application: a PATH that the server does not
    /// have, or a token that does not authorize the client.
    Close {
        code: SessionCloseErrorCode,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FlowControlState {
    Blocked,
    Unblocked,
}

/// `Eout`: the control plane, to the application.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// The peer's SETUP arrived. Requests may follow.
    Setup(Setup),
    /// The same type as in `Command`, from the peer.
    Control {
        request_id: RequestId,
        message: ControlMessage,
    },
    /// The peer ended a request that it made, or stopped serving ours. Also if an
    /// update of a track that we publish has failed: that ends it too. `None`: a
    /// normal end by FIN. All namespaces reported on the request are gone.
    Cancel {
        request_id: RequestId,
        code: Option<ResetStreamErrorCode>,
    },
    /// Whether this stream can take more objects. A new stream starts blocked. An
    /// application that writes to a blocked stream may get `TooFarBehind`; the
    /// item was not taken then, and may come again after the next `Unblocked`.
    FlowControl {
        request_id: RequestId,
        data_stream_id: DataStreamId,
        state: FlowControlState,
    },
    /// Terminal for a stream that we were sending, if it did not end with our
    /// own `EndOf...` or `Reset`: a timeout, or STOP_SENDING from the peer.
    DeliveryCancelled {
        request_id: RequestId,
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    },
    /// Every byte of a stream that we sent was acknowledged. May also come after the
    /// request has ended. Optional, with `EventSettings::delivery`.
    Delivered {
        request_id: RequestId,
        data_stream_id: DataStreamId,
        /// Since the subgroup was complete, as for its delivery timeout.
        latency: Duration,
    },
    /// Optional.
    PublisherStats {
        request_id: RequestId,
        event: MoQStatsEvent,
    },
    /// Optional.
    SubscriberStats {
        request_id: RequestId,
        event: MoQStatsEvent,
    },
    /// One direction of the session has reached its limit (`BufferingThresholds`),
    /// or has room again. In bytes. Optional, with `EventSettings::stats`.
    Buffered { send: usize, receive: usize },
    /// One control message, encoded. For logs, but it may hold authorization
    /// tokens. Optional.
    Frame {
        direction: Direction,
        stream_id: StreamId,
        message: Bytes,
    },
    /// The application polled too slowly: this many optional events are gone.
    Lost { count: u64 },
    /// The peer is going away. From now on we can make no new requests.
    Goaway(Goaway),
    /// Always the last event. If the connection was lost without a code, this
    /// is INTERNAL_ERROR and `by_peer` is false.
    Closed {
        code: SessionCloseErrorCode,
        by_peer: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Direction {
    Sent,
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
