//! WebTransport on Cloudflare's `quiche`.
//!
//! See [`transport::quic::quiche`](crate::transport::quic::quiche) for the transport below. What it
//! says is true here too, except for the versions of MOQT: over WebTransport, the server chooses.
//! The configurations have to come from this module: they are for HTTP/3.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use moqp::Version;
use quiche::Config;

use super::{ALPN, WebTransport, WebTransportConnection};
use crate::Runtime;
use crate::transport::quic::quiche::config::{
    alpn, client_config_for, configure_for, server_config_for,
};
use crate::transport::quic::quiche::{QuicheConnection, QuicheTransport};

/// WebTransport on a [`QuicheTransport`].
pub type QuicheWebTransport = WebTransport<QuicheTransport>;

/// A connection of a [`QuicheWebTransport`].
pub type QuicheWebTransportConnection = WebTransportConnection<QuicheConnection>;

/// Creates the configuration of a client. The rest is as in
/// [`transport::quic::quiche::client_config`].
///
/// [`transport::quic::quiche::client_config`]: crate::transport::quic::quiche::client_config
pub fn client_config() -> quiche::Result<Config> {
    client_config_for(&[ALPN])
}

/// Creates the configuration of a server that takes clients over WebTransport, and also over native
/// QUIC with one of the versions in `native`.
///
/// If a client can do both, it gets what it names first. If `native` is empty, only WebTransport is
/// left. It still needs a certificate and its key.
pub fn server_config(native: &[Version]) -> quiche::Result<Config> {
    server_config_for(&protocols(native))
}

/// Changes the settings of a `Config` in the same way: see [`transport::quic::quiche::configure`].
/// For a client, `native` is empty.
///
/// [`transport::quic::quiche::configure`]: crate::transport::quic::quiche::configure
pub fn configure(config: &mut Config, native: &[Version]) -> quiche::Result<()> {
    configure_for(config, &protocols(native))
}

fn protocols(native: &[Version]) -> Vec<&'static [u8]> {
    let mut protocols = alpn(native);
    protocols.push(ALPN);
    protocols
}

impl WebTransport<QuicheTransport> {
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
        config: Config,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuicheTransport::client(runtime.clone(), local, config)?;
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
        config: Config,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuicheTransport::server(runtime.clone(), local, config)?;
        Ok(Self::new(runtime, quic, versions))
    }
}
