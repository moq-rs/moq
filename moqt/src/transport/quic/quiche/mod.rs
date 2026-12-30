//! Native QUIC, on Cloudflare's [`quiche`].
//!
//! `quiche` has no I/O and no tasks. [`QuicheTransport`] has the socket, and a task that sorts the
//! packets that arrive. Each [`QuicheConnection`] sends its own packets, keeps its time, and
//! translates between the messages of the core and the streams of `quiche`. Tasks, sockets and
//! timers all come from the [`Runtime`](crate::Runtime).
//!
//! `quiche` reads the clock of the system itself. So the runtime has to use the same clock, and one
//! that makes its own time for tests does not work.
//!
//! # Differences from `quinn`
//!
//! - If both sides know several versions of MOQT, the first one of the client is chosen. The server
//!   cannot prefer another.
//! - It does not use ECN, and a server does not ask clients to prove their address with a Retry.
//! - `quiche` checks no certificate unless it is told to. [`client_config`] does that.
//! - The default congestion control does not pace its packets, so more of them get lost when a link
//!   is full. `Config::set_cc_algorithm` changes it.
//! - After a loss, `quiche` looks at all data of the stream that is under way. With a large
//!   congestion window, that takes some milliseconds.
//!
//! # Examples
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use moqt::Runtime;
//! use moqt::proto::Version;
//! use moqt::transport::quic::quiche::{QuicheTransport, client_config};
//!
//! fn client(runtime: Arc<dyn Runtime>) -> Result<QuicheTransport, Box<dyn std::error::Error>> {
//!     let config = client_config(Version::ALL)?;
//!     Ok(QuicheTransport::client(runtime, "[::]:0".parse()?, config)?)
//! }
//! ```

mod carrier;
pub(in crate::transport) mod config;
mod connection;
mod endpoint;
mod streams;

/// For the types of the configuration.
pub use ::quiche;

pub use config::{client_config, configure, server_config};
pub use connection::{ConnectionError, QuicheConnection};
pub use endpoint::QuicheTransport;
