//! Native QUIC, on `quinn-proto`.
//!
//! [`QuinnTransport`] has the socket, with a task that moves the packets. Each
//! [`QuinnConnection`] does its own work when its session polls it.

mod config;
mod connection;
mod endpoint;
mod sans_io;
#[cfg(test)]
mod tests;

/// For the types of the configuration.
pub use quinn_proto;
pub use rustls;

pub use config::{client_config, server_config, transport_config};
pub use connection::QuinnConnection;
pub use endpoint::QuinnTransport;
