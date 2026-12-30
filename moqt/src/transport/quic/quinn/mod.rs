//! Native QUIC, on [`quinn`].
//!
//! `quinn` has the socket, the packets and the timers, with tasks of its own on the
//! [`Runtime`](crate::Runtime). [`QuinnTransport`] is one of its endpoints. A [`QuinnConnection`]
//! translates between the messages of the core and the streams of `quinn`, and decides whose data
//! goes first.
//!
//! TLS comes from [`rustls`]. This crate chooses no crypto provider, so the application configures
//! one, together with the certificates.
//!
//! # Examples
//!
//! A client that trusts the certificates in `roots`:
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use moqt::Runtime;
//! use moqt::proto::Version;
//! use moqt::transport::quic::quinn::{QuinnTransport, client_config, rustls, transport_config};
//!
//! fn client(
//!     runtime: Arc<dyn Runtime>,
//!     roots: rustls::RootCertStore,
//! ) -> Result<QuinnTransport, Box<dyn std::error::Error>> {
//!     let tls = rustls::ClientConfig::builder()
//!         .with_root_certificates(roots)
//!         .with_no_client_auth();
//!     let config = client_config(tls, Version::ALL, transport_config())?;
//!     Ok(QuinnTransport::client(runtime, "[::]:0".parse()?, config)?)
//! }
//! ```

pub(in crate::transport) mod config;
mod connection;
mod endpoint;
mod library;

/// For the types of the configuration.
pub use quinn;
pub use rustls;

pub use config::{client_config, server_config, transport_config};
pub use connection::QuinnConnection;
pub use endpoint::QuinnTransport;
