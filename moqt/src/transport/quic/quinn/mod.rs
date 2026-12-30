//! Native QUIC, on [`quinn`].
//!
//! `quinn` has the socket, the packets and the timers, with tasks of its own on the
//! [`Runtime`](crate::Runtime). [`QuinnTransport`] is one of its endpoints. A [`QuinnConnection`]
//! translates between the messages of the core and the streams of `quinn`, and decides whose data
//! goes first.
//!
//! TLS comes from [`rustls`]. The application chooses its crypto provider and the certificates. The
//! provider `aws_lc_rs` is there with this feature.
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
//!     let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
//!     let tls = rustls::ClientConfig::builder_with_provider(provider)
//!         .with_safe_default_protocol_versions()?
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
