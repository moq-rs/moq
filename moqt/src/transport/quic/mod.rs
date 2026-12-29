//! Native QUIC: MOQT directly on the streams and datagrams of a connection.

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
    type Connection: QuicConnection;

    /// The same as `Transport::connect`. `server_name` is what the certificate must be for: a
    /// name, or an address.
    fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<Self::Connection, TransportError>;

    /// The same as `Transport::poll_accept`.
    fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<Self::Connection>>;

    /// How many clients may be connected.
    fn set_max_connections(&self, max_connections: usize);
}

/// One connection of a `QuicTransport`. Its codes are those on the wire, and the number of a
/// `StreamId::Peer` is that of QUIC.
pub trait QuicConnection: Connection {
    /// The one that ALPN has settled, after the handshake.
    fn protocol(&self) -> Option<Vec<u8>>;
}
