//! On `web-transport-quinn`.
//!
//! The socket and the connections are those of [`QuinnTransport`]: a server takes clients over
//! WebTransport and over native QUIC on the same port. ALPN tells which one a client wants.
//!
//! The library starts a small task for each session, on the runtime that `quinn` finds by
//! itself: `tokio` if the session runs there, else `smol`. With any other one, a handshake
//! ends with an error.
//!
//! [`QuinnTransport`]: crate::transport::quic::quinn::QuinnTransport

mod connection;
mod endpoint;
mod library;

/// For the types that it has.
pub use web_transport_quinn;

pub use connection::QuinnWebTransportConnection;
pub use endpoint::{QuinnWebTransport, client_config, server_config};
