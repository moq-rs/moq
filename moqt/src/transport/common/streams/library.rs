use std::fmt::Debug;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use moqp::SessionCloseErrorCode;

use crate::TransportError;

/// It holds what it needs, so it can wait next to the connection.
pub(in crate::transport) type Later<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// One connection of a library with async streams, after its handshake: of QUIC, or a
/// session of WebTransport.
///
/// Codes are those of MOQT, wherever the library puts them. If the connection has ended,
/// the futures are ready with `None`, and `closed` says why.
pub(in crate::transport) trait Library: Debug + Send + 'static {
    type Send: SendStream;
    type Receive: ReceiveStream;

    /// When the peer allows it. Until something is written, the peer sees nothing of the
    /// stream.
    fn open_uni(&self) -> Later<Option<Self::Send>>;
    fn open_bidi(&self) -> Later<Option<(Self::Send, Self::Receive)>>;
    fn accept_uni(&self) -> Later<Option<Self::Receive>>;
    fn accept_bidi(&self) -> Later<Option<(Self::Send, Self::Receive)>>;
    fn read_datagram(&self) -> Later<Option<Bytes>>;
    fn closed(&self) -> Later<End>;

    /// Never waits. If there is no room, datagrams are lost.
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError>;
    fn max_datagram_size(&self) -> Option<usize>;

    /// `None`: the library takes only as much as the network can take now.
    fn network(&self) -> Option<Network>;
    /// How much data the library may hold that is not acknowledged. Only if there is a
    /// `network`.
    fn set_send_window(&self, bytes: u64);

    fn close(&mut self, code: SessionCloseErrorCode, reason: &str);
    /// After `close`: what tells the peer has left.
    fn has_told(&self) -> bool;
    /// For how long to wait for `has_told`.
    fn patience(&self) -> Duration;
}

/// Why a connection has ended.
#[derive(Debug)]
pub(in crate::transport) struct End {
    /// If the peer has closed the session.
    pub(in crate::transport) code: Option<SessionCloseErrorCode>,
    pub(in crate::transport) error: TransportError,
}

/// What the congestion control says.
#[derive(Debug)]
pub(in crate::transport) struct Network {
    pub(in crate::transport) window: u64,
    /// The window grows by all that is acknowledged.
    pub(in crate::transport) is_slow_start: bool,
    pub(in crate::transport) rtt: Duration,
}

/// How the sending half of a stream has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::transport) enum SendEnd {
    /// The peer has everything.
    #[cfg_attr(not(feature = "transport-quinn"), allow(dead_code))] // Only `quinn` says so.
    Acknowledged,
    /// It has ended, and the library does not say when the peer has everything.
    Sent,
    /// The peer does not want it any more. The session has to reset it.
    Stopped(u64),
    /// The connection.
    Lost,
}

pub(in crate::transport) trait SendStream: Debug + Send + 'static {
    /// Ready once.
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd>;
    /// Takes as much of the chunks as there is room for, and says how many bytes. What it
    /// has taken is gone from the chunks, or not: the caller has to know. An error: it takes
    /// no data any more, and `poll_end` says why.
    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        chunks: &mut [Bytes],
    ) -> Poll<Result<usize, SendEnd>>;
    fn finish(&mut self);
    fn reset(&mut self, code: u64);
    /// A higher number is sent first.
    fn set_priority(&mut self, number: i32);
}

/// Why nothing can be read any more.
#[derive(Debug)]
pub(in crate::transport) enum ReadError {
    Reset(u64),
    /// The connection.
    Lost,
    Other(TransportError),
}

pub(in crate::transport) trait ReceiveStream: Debug + Send + 'static {
    /// No other stream of the peer has the same.
    fn id(&self) -> u64;
    /// At most `max_length` bytes. If that is 0, it only looks for the end, and may find
    /// "no end yet", which is an empty piece. `None`: the peer has finished it.
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>>;
    fn stop(&mut self, code: u64);
}
