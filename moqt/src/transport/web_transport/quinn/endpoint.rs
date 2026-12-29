use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};

use moqp::Version;
use quinn::crypto::rustls::NoInitialCipherSuite;
use quinn::{ClientConfig, ServerConfig, TransportConfig};

use super::connection::{QuinnWebTransportConnection, Side};
use crate::transport::quic::quinn::config::{alpn, client_config_for, server_config_for};
use crate::transport::quic::quinn::{QuinnTransport, rustls};
use crate::transport::web_transport::{ALPN, request};
use crate::transport::{Connection, Transport};
use crate::{MoQUri, Runtime, TransportError};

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

/// WebTransport on a `QuinnTransport`. Each session has a connection of its own.
///
/// It connects over WebTransport only. It accepts native QUIC as well, if the configuration
/// of the server allows that.
#[derive(Debug)]
pub struct QuinnWebTransport {
    runtime: Arc<dyn Runtime>,
    quic: QuinnTransport,
    versions: Arc<[Version]>,
}

impl QuinnWebTransport {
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

    /// With a transport that is there already, on the same runtime. Its configurations have
    /// to be those of this module.
    pub fn new(runtime: Arc<dyn Runtime>, quic: QuinnTransport, versions: &[Version]) -> Self {
        Self {
            runtime,
            quic,
            versions: versions.into(),
        }
    }

    /// How many clients may be connected. The default is 1024.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.quic.set_max_connections(max_connections);
    }

    /// For its other settings, and for statistics.
    pub fn quic(&self) -> &QuinnTransport {
        &self.quic
    }

    /// The same as `Transport::poll_accept`, with the type of the connection.
    pub fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuinnWebTransportConnection>> {
        self.quic.poll_incoming(cx).map(|quic| {
            let side = Side::Server(self.versions.clone());
            let runtime = self.runtime.clone();
            Some(QuinnWebTransportConnection::new(runtime, quic?, side))
        })
    }

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        std::future::poll_fn(|cx| self.poll_accept(cx)).await
    }
}

impl Transport for QuinnWebTransport {
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError> {
        let side = Side::Client(Box::new(request(uri, &self.versions)?));
        let quic = self.quic.open(remote, uri.host())?;
        let runtime = self.runtime.clone();
        let connection = QuinnWebTransportConnection::new(runtime, quic, side);
        Ok(Box::new(connection))
    }

    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>> {
        let connection = self.poll_incoming(cx);
        connection.map(|connection| Some(Box::new(connection?) as _))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.quic.local_addr()
    }

    fn close(&self) {
        self.quic.close();
    }
}
