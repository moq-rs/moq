//! Media over QUIC Transport, drafts 18 and 22, for applications.
//!
//! The network around the protocol core `moqp`: client, server, transports and the
//! UDP loop. The core is available as [`proto`].
//!
//! The client and the server know a transport only by the traits in [`transport`].
//! [`transport::quinn`] is the one for native QUIC.

#![warn(rust_2018_idioms)]

mod moq_client;
mod moq_server;
#[cfg(feature = "quinn")]
mod send_queue;
mod session_driver;
pub mod transport;
#[cfg(feature = "tokio")]
mod udp;

pub use moqp as proto;

pub use moq_client::{MoQClient, MoQClientError};
pub use moq_server::MoQServer;
pub use transport::{
    AdapterEvent, Connection, ConnectionEvent, EcnCodepoint, ExchangeError, Packet, SessionId,
    TransportAdapter, exchange,
};
#[cfg(feature = "tokio")]
pub use udp::{UdpDriver, UdpOutput};
