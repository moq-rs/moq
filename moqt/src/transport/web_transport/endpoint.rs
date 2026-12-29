use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};

use moqp::Version;

use super::WebTransportConnection;
use super::http3::{Side, request};
use crate::transport::quic::QuicTransport;
use crate::transport::{Connection, Transport};
use crate::{MoQUri, Runtime, TransportError};

/// WebTransport on a transport for QUIC. Each session has a connection of its own.
///
/// It has no socket and no task: those are of the transport below. It connects over
/// WebTransport only. It accepts native QUIC as well, if the configuration of the server
/// allows that.
#[derive(Debug)]
pub struct WebTransport<T> {
    runtime: Arc<dyn Runtime>,
    quic: T,
    versions: Vec<Version>,
}

impl<T: QuicTransport> WebTransport<T> {
    /// `quic` has to be on the same runtime, and its configurations have to be for
    /// WebTransport. A client offers these versions, and the server chooses. If a client
    /// offers several, the first one here wins.
    pub fn new(runtime: Arc<dyn Runtime>, quic: T, versions: &[Version]) -> Self {
        Self {
            runtime,
            quic,
            versions: versions.to_vec(),
        }
    }

    /// How many clients may be connected. The default is 1024.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.quic.set_max_connections(max_connections);
    }

    /// The one below, for its other settings.
    pub fn quic(&self) -> &T {
        &self.quic
    }

    /// The same as `Transport::poll_accept`, with the type of the connection.
    pub fn poll_incoming(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<WebTransportConnection<T::Connection>>> {
        self.quic.poll_incoming(cx).map(|quic| {
            let side = Side::Server(self.versions.clone());
            let runtime = self.runtime.clone();
            Some(WebTransportConnection::new(runtime, quic?, side))
        })
    }

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }
}

impl<T: QuicTransport> Transport for WebTransport<T> {
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError> {
        let request = request(uri, &self.versions).map_err(TransportError::new)?;
        let side = Side::Client(Box::new(request), self.versions.clone());
        let quic = self.quic.open(remote, uri.host())?;
        let runtime = self.runtime.clone();
        let connection = WebTransportConnection::new(runtime, quic, side);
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
