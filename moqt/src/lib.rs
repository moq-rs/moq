//! The async layer of MoQ Transport, drafts 18 and 22.
//!
//! The protocol itself is in `moqp`, without I/O, and available here as [`proto`]. This
//! crate connects it with an async runtime and a transport, each behind traits:
//!
//! - [`runtime`]: an async runtime, like `tokio` or `smol`. Included: `tokio`.
//! - [`transport`]: a transport, like QUIC or WebTransport. Included: QUIC.
//!
//! [`MoQClient`] and [`MoQServer`] put a session on a transport. [`UdpHandle`] runs one
//! of them on a socket, with a task of the runtime.
//!
//! # Features
//!
//! They only add something, and both are on by default.
//!
//! - `transport-quinn`: `transport::quinn`, native QUIC on `quinn-proto`.
//! - `runtime-tokio`: `runtime::TokioRuntime`.

#![warn(rust_2018_idioms)]

mod moq_client;
mod moq_server;
pub mod runtime;
#[cfg(feature = "transport-quinn")]
mod send_queue;
mod session_driver;
pub mod transport;
mod udp;

pub use moqp as proto;

pub use moq_client::{MoQClient, MoQClientError};
pub use moq_server::MoQServer;
#[cfg(feature = "runtime-tokio")]
pub use runtime::TokioRuntime;
pub use runtime::{AsyncTimer, AsyncUdpSocket, Runtime, default_runtime};
pub use transport::{
    AdapterEvent, Connection, ConnectionEvent, EcnCodepoint, ExchangeError, Packet, SessionId,
    Transport, exchange,
};
pub use udp::{UdpHandle, UdpOutput};
