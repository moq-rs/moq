//! What a session needs from a transport: a [`Connection`] for itself, and a [`Transport`] that
//! opens and accepts them.
//!
//! These are ready to use, each behind a feature:
//!
//! | Feature | Transport |
//! | --- | --- |
//! | `transport-quinn` | `QuinnTransport` in [`quic::quinn`] |
//! | `transport-quiche` | `QuicheTransport` in [`quic::quiche`] |
//! | `web-transport-quinn` | `QuinnWebTransport` in [`web_transport::quinn`] |
//! | `web-transport-quiche` | `QuicheWebTransport` in [`web_transport::quiche`] |
//!
//! # Your own transport
//!
//! Implement the two traits. They are async, and speak in the messages of the core, so that a
//! library without I/O fits under them as well as an async one. All that a session needs is in
//! [`Connection`]; [`Transport`] makes a transport interchangeable for the application.
//!
//! For another QUIC library, implement [`quic::QuicTransport`] and [`quic::QuicConnection`] too.
//! Then [`web_transport::WebTransport`] works on top of it.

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
pub(crate) mod common;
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

use moqp::transport::{TransportAction, TransportInput, TransportType};
use moqp::{Timed, Version};

use crate::{MoQUri, TransportError};

/// Unidirectional streams that the peer can have open, with our transports: its control stream and
/// its data.
pub(crate) const MAX_DATA_STREAMS: u32 = 1024;

/// The same for bidirectional streams. Each of them is a request.
#[cfg(any(
    feature = "transport-quinn",
    feature = "transport-quiche",
    feature = "web-transport-quinn",
    feature = "web-transport-quiche"
))]
pub(crate) const MAX_REQUEST_STREAMS: u32 = 1024;

/// One connection, for one session.
///
/// It carries out the actions of the core, and reports what has happened. What is below it, packets
/// or the streams of a library, is its own business.
///
/// # Contract
///
/// After `Poll::Pending`, a method wakes the task whenever there is something to do, not only when
/// it is ready. Whoever has a connection keeps polling one of its methods: that also moves its
/// packets and keeps its time.
///
/// An implementation has to
///
/// - carry out the actions in their order, and ignore those after `CloseSession`;
/// - throw away what it buffers for a stream on `ResetStream`;
/// - report `Written` for all streams: without it, data streams stop after a few KiB, and request
///   streams with many messages end;
/// - report what concerns only one stream as a [`TransportInput`], never as the end of the
///   connection;
/// - let the peer open more unidirectional streams than
///   [`max_unread_streams`](moqp::settings::MoQSettings::max_unread_streams). Otherwise streams
///   that nobody reads can take all the places, and nothing else gets through. The transports of
///   this crate allow 1,024;
/// - limit the streams of both kinds, because a session keeps something for each of them: see
///   [`MoQSettings`](moqp::settings::MoQSettings#memory). The transports of this crate allow 1,024
///   requests, too.
///
/// The documentation of an implementation should say how long the longest piece of
/// [`StreamData`](TransportInput::StreamData) is, and how large the largest buffer that such a piece
/// can be a part of. A session copies what it keeps, but a stream that nobody has looked at yet can
/// hold one such buffer. With `quinn`, those are 4 KiB and 64 KiB, and with `quiche` 16 KiB each.
///
/// Dropping it ends the connection, if nothing has ended it before.
pub trait Connection: Debug + Send + 'static {
    /// Waits for the handshake. This comes first, and is ready only once.
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>>;

    /// Returns the next input for the core.
    ///
    /// If the connection is lost or the peer has closed it, the last input is `SessionEnd`. All
    /// that has arrived comes before it, also of streams that the session has stopped reading. It keeps
    /// to its limits all the same, see [`SetReadable`](TransportAction::SetReadable). After
    /// `SessionEnd`, or after `CloseSession`, nothing comes any more.
    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>>;

    /// Takes an action, and never waits. The next [`poll_read`](Self::poll_read) carries it out.
    ///
    /// There is little to buffer, because the core sends only as much as `Written` allows.
    fn handle_write(&mut self, action: Timed<TransportAction>);

    /// Waits until the peer has been told that the session is over, as far as that can be known.
    /// This follows `CloseSession` or `SessionEnd`.
    ///
    /// The peer may be gone, so an implementation must not wait for its answer without a limit.
    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()>;

    /// Returns why the connection was lost, if it was.
    fn error(&self) -> Option<TransportError>;

    /// Returns the address of the peer, for example for a log. It is known from the beginning, also
    /// before the handshake, and changes if the peer moves to another network.
    ///
    /// On a socket for IPv6, a peer with IPv4 has a mapped address, like `::ffff:192.0.2.1`. `None`
    /// means that the transport cannot tell it. This is the default.
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
}

/// What the handshake has settled.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Connected {
    /// The version of the protocol that both sides have agreed on, by ALPN or by the protocol of
    /// WebTransport. With `None`, there will be no session.
    pub version: Option<Version>,
    /// Whether this is native QUIC or WebTransport.
    pub transport_type: TransportType,
    /// Whether the connection can carry datagrams. MOQT needs them (section 6.2).
    pub supports_datagrams: bool,
    /// What a client wants, if the transport has told the server. WebTransport does. Over native
    /// QUIC, the SETUP says it instead, and this is `None`.
    pub uri: Option<MoQUri>,
}

impl Connected {
    /// Creates a value without a `uri`.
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

/// Opens connections and accepts them.
///
/// A transport has its own socket, and all its connections share it. One transport can be a client
/// and a server at the same time.
pub trait Transport: Debug + Send + Sync + 'static {
    /// Begins to connect to `remote`. The handshake is up to [`Connection::poll_connected`].
    ///
    /// The certificate of the server must be for the host of `uri`. Over WebTransport, the server
    /// also gets the authority and the path of `uri`.
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError>;

    /// Returns the next connection that a client has opened, before its handshake. `None` means
    /// that there will be no more, because the transport is closed or its socket has failed.
    ///
    /// Clients above the limit on connections are refused, and do not show up here.
    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>>;

    /// Returns the address of the socket.
    fn local_addr(&self) -> io::Result<SocketAddr>;

    /// Stops accepting connections. Those that are open go on.
    fn close(&self);
}

impl dyn Transport {
    /// Waits for `poll_accept`. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }
}
