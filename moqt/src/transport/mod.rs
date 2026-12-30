//! What a session needs from a transport: a [`Connection`] for itself, and a
//! [`Transport`] that opens and accepts them.
//!
//! Both are async, and speak in the messages of the core. So a library without I/O fits
//! under them as well as an async one, and QUIC as well as WebTransport.
//!
//! Only the modules in here know a transport library.

#[cfg(any(
    feature = "transport-quiche",
    feature = "transport-quinn",
    feature = "web-transport-quiche",
    feature = "web-transport-quinn"
))]
// `quiche` needs only the `SendQueue`.
#[cfg_attr(
    not(any(feature = "transport-quinn", feature = "web-transport-quinn")),
    allow(dead_code, unused_imports)
)]
mod common;
#[cfg(any(
    feature = "transport-quiche",
    feature = "transport-quinn",
    feature = "web-transport-quiche",
    feature = "web-transport-quinn"
))]
pub mod quic;
#[cfg(any(feature = "web-transport-quiche", feature = "web-transport-quinn"))]
pub mod web_transport;

use std::fmt::Debug;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::task::{Context, Poll};

use moqp::{Timed, TransportAction, TransportInput, TransportType, Version};

use crate::{MoQUri, TransportError};

/// One connection, for one session. Its upper side is the boundary of the core,
/// reversed. What is below it, packets or the streams of a library, is its own business.
///
/// After `Poll::Pending`, a method wakes the task when there is something to do, not only
/// when it is ready. Whoever has a connection polls one of them all the time: that also
/// moves its packets and keeps its time.
///
/// It has to
///
/// - carry out the actions in their order, and ignore those after `CloseSession`;
/// - throw away what it buffers for a stream on `ResetStream`;
/// - report `Written` for data streams, or they stop after a few KiB, and for request streams, or
///   those with many messages end;
/// - report what concerns only one stream as a `TransportInput`, never as the end of the
///   connection.
///
/// Dropping it ends the connection, if nothing has ended it before.
pub trait Connection: Debug + Send + 'static {
    /// The handshake. It comes first, and is ready once.
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>>;

    /// The next input for the core. If the connection is lost, or the peer has closed it,
    /// the last one is `SessionEnd`. After that, or after `CloseSession`, nothing comes
    /// any more.
    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>>;

    /// Takes an action, and never waits. The core sends only as much as `Written` allows,
    /// so there is little to buffer. The next `poll_read` carries it out.
    fn handle_write(&mut self, action: Timed<TransportAction>);

    /// Follows `CloseSession` or `SessionEnd`. Ready when the peer has been told, as far
    /// as we can know: it may be gone, so nobody waits for an answer.
    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()>;

    /// Why the connection was lost, if it was.
    fn error(&self) -> Option<TransportError>;
}

/// What the handshake has settled.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Connected {
    /// The one that the two sides have agreed on, by ALPN or by the protocol of
    /// WebTransport. `None`: none that we know. Then there will be no session.
    pub version: Option<Version>,
    pub transport_type: TransportType,
    /// MOQT needs them (6.2).
    pub supports_datagrams: bool,
    /// What a client wants to have, if the transport has told the server: that of
    /// WebTransport does. Over QUIC, SETUP says it.
    pub uri: Option<MoQUri>,
}

impl Connected {
    /// Without a `uri`.
    pub const fn new(
        version: Option<Version>,
        transport_type: TransportType,
        supports_datagrams: bool,
    ) -> Self {
        Self {
            version,
            transport_type,
            supports_datagrams,
            uri: None,
        }
    }
}

/// Opens connections and accepts them. It has its own socket and tasks, and all its
/// connections share them.
pub trait Transport: Debug + Send + Sync + 'static {
    /// Begins to connect. The handshake is up to `Connection::poll_connected`.
    ///
    /// The certificate has to be for the host of `uri`. Over WebTransport, the server also
    /// gets its authority and its path.
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError>;

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more, because the transport is closed or its socket has failed. Those above the
    /// limit on connections were refused before.
    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>>;

    fn local_addr(&self) -> io::Result<SocketAddr>;

    /// Accepts no connections any more. Those that are there go on.
    fn close(&self);
}

impl dyn Transport {
    /// Waits for `poll_accept`. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }
}
