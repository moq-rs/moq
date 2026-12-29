//! WebTransport on `quinn`.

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

/// WebTransport on a `QuinnTransport`.
pub type QuinnWebTransport = WebTransport<QuinnTransport>;

/// A connection of a `QuinnWebTransport`.
pub type QuinnWebTransportConnection = WebTransportConnection<QuinnConnection>;

/// For clients. `transport` comes from [`transport_config`].
///
/// [`transport_config`]: crate::transport::quic::quinn::transport_config
pub fn client_config(
    tls: rustls::ClientConfig,
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    client_config_for(tls, vec![ALPN.into()], transport)
}

/// For a server that takes clients over WebTransport, and also those over native QUIC with
/// one of these versions. If a client can do both, it gets native QUIC, which has less to
/// send. With no versions, only WebTransport is left.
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
    /// For clients, on this address. It offers these versions, and the server chooses.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ClientConfig,
        versions: &[Version],
    ) -> io::Result<Self> {
        let quic = QuinnTransport::client(runtime.clone(), local, config)?;
        Ok(Self::new(runtime, quic, versions))
    }

    /// For a server, on this address. If a client offers several of these versions, the
    /// first one here wins.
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
