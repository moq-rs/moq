//! WebTransport on Cloudflare's `quiche`.
//!
//! What [`transport::quic::quiche`](crate::transport::quic::quiche) says of it is true here,
//! too, except for the versions of MOQT: over WebTransport, the server chooses.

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

/// WebTransport on a `QuicheTransport`.
pub type QuicheWebTransport = WebTransport<QuicheTransport>;

/// A connection of a `QuicheWebTransport`.
pub type QuicheWebTransportConnection = WebTransportConnection<QuicheConnection>;

/// For clients. The rest is as in [`transport::quic::quiche::client_config`].
///
/// [`transport::quic::quiche::client_config`]: crate::transport::quic::quiche::client_config
pub fn client_config() -> quiche::Result<Config> {
    client_config_for(&[ALPN])
}

/// For a server that takes clients over WebTransport, and also those over native QUIC with
/// one of these versions. If a client can do both, it gets what it names first. With no
/// versions, only WebTransport is left. It still needs a certificate and its key.
pub fn server_config(native: &[Version]) -> quiche::Result<Config> {
    server_config_for(&protocols(native))
}

/// The same settings for a `Config` that is there already: see
/// [`transport::quic::quiche::configure`]. A client has no native versions.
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
    /// For clients, on this address. It offers these versions, and the server chooses.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: Config,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuicheTransport::client(runtime.clone(), local, config)?;
        Ok(Self::new(runtime, quic, versions))
    }

    /// For a server, on this address. If a client offers several of these versions, the
    /// first one here wins.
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
