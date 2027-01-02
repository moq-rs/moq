//! What a session and its transport say to each other.
//!
//! Whoever connects a session to a QUIC library needs these types. Everything that happens on the
//! connection goes into the session as a [`TransportInput`], and everything that the session wants from
//! it comes out as a [`TransportAction`].

use std::cmp::Ordering;

use crate::RequestId;
use crate::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use bytes::Bytes;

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
    /// [`MoQSettings::drain_flush_timeout`](crate::settings::MoQSettings::drain_flush_timeout).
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
    /// [`per_session_receive_at_end`](crate::settings::BufferingThresholds::per_session_receive_at_end), and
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

/// Whether data can flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FlowControlState {
    /// No more for now.
    Blocked,
    /// There is room.
    Unblocked,
}
