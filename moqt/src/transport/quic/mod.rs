//! Native QUIC: MOQT directly on the streams and datagrams of a connection.
//!
//! The two traits in here are for transports that something else can go on top of, like
//! [`WebTransport`](crate::transport::web_transport). An application does not need them.

#[cfg(any(feature = "transport-quiche", feature = "web-transport-quiche"))]
pub mod quiche;
#[cfg(any(feature = "transport-quinn", feature = "web-transport-quinn"))]
pub mod quinn;

use std::net::SocketAddr;
use std::task::{Context, Poll};

use super::{Connection, Transport};
use crate::TransportError;

/// A transport for QUIC that another protocol can go on top of, like WebTransport.
pub trait QuicTransport: Transport {
    /// The type of its connections.
    type Connection: QuicConnection;

    /// Begins to connect, as [`Transport::connect`] does.
    ///
    /// The certificate must be for `server_name`, which is a name or an IP address.
    fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<Self::Connection, TransportError>;

    /// Returns the next connection that a client has opened, as [`Transport::poll_accept`] does.
    fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<Self::Connection>>;

    /// Sets how many clients may be connected at the same time.
    fn set_max_connections(&self, max_connections: usize);
}

/// One connection of a [`QuicTransport`].
///
/// Its codes are those on the wire, and the number of a `StreamId::Peer` is the stream ID of QUIC.
pub trait QuicConnection: Connection {
    /// Returns the protocol that ALPN has settled, after the handshake.
    fn protocol(&self) -> Option<Vec<u8>>;
}
