//! WebTransport over HTTP/3, for peers that cannot use QUIC directly, like a browser.
//!
//! [`WebTransport`] goes on top of any [`QuicTransport`], which has the socket, the packets and the
//! time. Between that one and the session, HTTP/3 is a protocol without I/O. The modules [`quinn`]
//! and [`quiche`] have it ready for each of the two libraries.
//!
//! The URI of a server is the same as for native QUIC, `moqt://host:port/path`. On the way it is an
//! `https` URI (section 6.2.1), and the protocols of WebTransport choose the version, not ALPN. For
//! a session, nothing else is different.
//!
//! A server can take native QUIC on the same port, if its configuration allows that.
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
