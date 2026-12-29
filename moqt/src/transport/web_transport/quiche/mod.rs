//! On `web-transport-quiche`.
//!
//! The library brings its own sockets, tasks and timers, all of them of `tokio`. So this
//! transport only works there, whatever `Runtime` a session has. Everything else is as with
//! the other transports.
//!
//! It has only WebTransport, not native QUIC on the same port.
//!
//! What a session writes to a stream right after a datagram can arrive before it, for example
//! that the track has ended: `quiche` takes turns, and the library does not say when a
//! datagram has left. QUIC does not promise that order, but the other transports keep it.

mod connection;
mod endpoint;
mod library;

/// For the types that it has.
pub use web_transport_quiche;

pub use connection::QuicheWebTransportConnection;
pub use endpoint::{QuicheWebTransport, client_builder, server_builder, settings};
