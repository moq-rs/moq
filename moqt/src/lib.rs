//! Media over QUIC Transport, drafts 18 and 22, for applications.
//!
//! The network around the protocol core `moqp`: transport adapters, the UDP
//! loop, client and server. The core is available as [`proto`].

#![warn(rust_2018_idioms)]

pub use moqp as proto;
