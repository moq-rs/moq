//! WebTransport on `quinn`.
//!
//! See [`transport::quic::quinn`](crate::transport::quic::quinn) for the transport below. The
//! configurations have to come from this module: they are for HTTP/3.
//!
//! # Examples
//!
//! A server that takes browsers and native clients on the same port:
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use moqt::Runtime;
//! use moqt::proto::Version;
//! use moqt::transport::quic::quinn::{rustls, transport_config};
//! use moqt::transport::web_transport::quinn::{QuinnWebTransport, server_config};
//!
//! fn listen(
//!     runtime: Arc<dyn Runtime>,
//!     tls: rustls::ServerConfig,
//! ) -> Result<QuinnWebTransport, Box<dyn std::error::Error>> {
//!     let config = server_config(tls, Version::ALL, transport_config())?;
//!     let local = "[::]:4433".parse()?;
//!     Ok(QuinnWebTransport::server(runtime, local, config, Version::ALL)?)
//! }
//! ```

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use moqp::Version;
use quinn::crypto::rustls::NoInitialCipherSuite;
use quinn::{ClientConfig, ServerConfig, TransportConfig};

use super::{ALPN, WebTransport, WebTransportConnection};
use crate::Runtime;
use crate::transport::quic::quinn::config::{alpn, client_config_for, server_config_for};
use crate::transport::quic::quinn::{QuinnConnection, QuinnTransport, rustls};

/// WebTransport on a [`QuinnTransport`].
pub type QuinnWebTransport = WebTransport<QuinnTransport>;

/// A connection of a [`QuinnWebTransport`].
pub type QuinnWebTransportConnection = WebTransportConnection<QuinnConnection>;

/// Creates the configuration of a client. `transport` comes from [`transport_config`].
///
/// This sets the ALPN protocols of `tls`.
///
/// [`transport_config`]: crate::transport::quic::quinn::transport_config
pub fn client_config(
    tls: rustls::ClientConfig,
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    client_config_for(tls, vec![ALPN.into()], transport)
}

/// Creates the configuration of a server that takes clients over WebTransport, and also over native
/// QUIC with one of the versions in `native`.
///
/// If a client can do both, it gets native QUIC, which has less to send. If `native` is empty, only
/// WebTransport is left. This sets the ALPN protocols of `tls`.
pub fn server_config(
    tls: rustls::ServerConfig,
    native: &[Version],
    transport: TransportConfig,
) -> Result<ServerConfig, NoInitialCipherSuite> {
    let mut protocols = alpn(native);
    protocols.push(ALPN.into());
    server_config_for(tls, protocols, transport)
}

impl WebTransport<QuinnTransport> {
    /// Creates a transport for clients on this local address. It offers these versions, and the
    /// server chooses.
    ///
    /// `config` comes from [`client_config`].
    ///
    /// # Errors
    ///
    /// Fails if the socket cannot be bound.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ClientConfig,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuinnTransport::client(runtime.clone(), local, config)?;
        Ok(Self::new(runtime, quic, versions))
    }

    /// Creates a transport for a server on this local address. If a client offers several of these
    /// versions, the first one here wins.
    ///
    /// `config` comes from [`server_config`].
    ///
    /// # Errors
    ///
    /// Fails if the socket cannot be bound.
    pub fn server(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ServerConfig,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuinnTransport::server(runtime.clone(), local, config)?;
        Ok(Self::new(runtime, quic, versions))
    }
}
