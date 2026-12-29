//! Native QUIC, on `quinn`.
//!
//! `quinn` has the socket, the packets and the time, with tasks of its own.
//! [`QuinnTransport`] is one of its endpoints. A [`QuinnConnection`] translates between the
//! messages of the core and the streams of `quinn`, and decides whose data goes first.

pub(in crate::transport) mod config;
mod connection;
mod endpoint;
pub(in crate::transport) mod library;

/// For the types of the configuration.
pub use quinn;
pub use rustls;

pub use config::{client_config, server_config, transport_config};
pub use connection::QuinnConnection;
pub use endpoint::QuinnTransport;
