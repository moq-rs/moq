//! Media over QUIC Transport, drafts 18 and 22, for applications.
//!
//! The network around the protocol core `moqp`: client, server, transports and the
//! UDP loop. The core is available as [`proto`].
//!
//! The client and the server know a transport only by the traits in [`transport`].
//! [`UdpHandle`] runs one of them on a socket. It knows the async runtime only by the
//! traits in [`runtime`].
//!
//! # Features
//!
//! They only add something, so any of them can be on together. All but the last are on
//! by default.
//!
//! - `transport-quinn`: `transport::quinn`, native QUIC on `quinn-proto`. It needs one
//!   of the crypto features.
//! - `runtime-tokio`: `runtime::TokioRuntime`.
//! - `crypto-aws-lc-rs`: TLS with `aws-lc-rs`. If both are on, this is the default.
//! - `crypto-ring`: TLS with `ring`. It has no post-quantum key exchange.

#![warn(rust_2018_idioms)]

#[cfg(all(
    feature = "transport-quinn",
    not(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))
))]
compile_error!("the feature `transport-quinn` needs `crypto-ring` or `crypto-aws-lc-rs`");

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
    TransportAdapter, exchange,
};
pub use udp::{UdpHandle, UdpOutput};
