//! WebTransport over HTTP/3, for peers that cannot use QUIC directly, like a browser.
//!
//! [`WebTransport`] goes on top of any [`QuicTransport`]: the one on `quinn` or the one on
//! `quiche`. That one has the socket, the packets and the time, on any
//! [`Runtime`](crate::Runtime). HTTP/3 in between is a protocol without I/O. A server takes
//! native QUIC on the same port, if its configuration allows that.
//!
//! The URI of a server is the same as for QUIC, `moqt://host:port/path`. On the way it is an
//! `https` URI (6.2.1), and the version is chosen by the protocols of WebTransport, not by
//! ALPN. For a session, nothing else is different.
//!
//! [`QuicTransport`]: crate::transport::quic::QuicTransport

mod connection;
mod endpoint;
mod error;
pub(crate) mod http3;
mod huffman;
pub(crate) mod messages;
mod parts;
pub(crate) mod qpack;
#[cfg(feature = "web-transport-quiche")]
pub mod quiche;
#[cfg(feature = "web-transport-quinn")]
pub mod quinn;
pub(crate) mod varint;

pub use connection::WebTransportConnection;
pub use endpoint::WebTransport;
pub use error::WebTransportError;

/// The one of HTTP/3.
const ALPN: &[u8] = b"h3";
