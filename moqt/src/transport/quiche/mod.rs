//! Native QUIC, on Cloudflare's `quiche`.
//!
//! `quiche` has no I/O and no tasks. [`QuicheTransport`] has the socket and a task that sorts
//! the packets which arrive. Each [`QuicheConnection`] sends its own packets, keeps its time,
//! and translates between the messages of the core and the streams of `quiche`. Tasks,
//! sockets and timers all come from the [`Runtime`](crate::Runtime).
//!
//! `quiche` reads the clock of the system itself, so the runtime has to use the same one:
//! it does not work on one that makes its own time, for tests.

mod carrier;
mod config;
mod connection;
mod endpoint;
mod streams;

/// For the types of the configuration.
pub use ::quiche;

pub use config::{client_config, configure, server_config};
pub use connection::{ConnectionError, QuicheConnection};
pub use endpoint::QuicheTransport;
