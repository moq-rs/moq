//! One connection of `quinn`.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use moqp::transport::{TransportAction, TransportInput, TransportType};
use moqp::{Timed, Version};
use quinn::crypto::rustls::HandshakeData;
use quinn::{Connecting, Runtime};

use super::library::Native;
use crate::TransportError;
use crate::transport::common::guests::Guest;
use crate::transport::common::streams::{Library, Streams};
use crate::transport::quic::QuicConnection;
use crate::transport::{Connected, Connection};

/// A connection of a [`QuinnTransport`](super::QuinnTransport).
#[derive(Debug)]
pub struct QuinnConnection {
    runtime: Arc<dyn Runtime>,
    /// Until the handshake is through.
    connecting: Option<Connecting>,
    /// From then on.
    streams: Option<Streams<Native>>,
    error: Option<TransportError>,
    _guest: Option<Guest>,
}

impl QuinnConnection {
    pub(super) fn new(
        runtime: Arc<dyn Runtime>,
        connecting: Connecting,
        guest: Option<Guest>,
    ) -> Self {
        Self {
            runtime,
            connecting: Some(connecting),
            streams: None,
            error: None,
            _guest: guest,
        }
    }

    /// Returns the connection of `quinn`, for example for its statistics. `None` before the
    /// handshake is complete.
    pub fn quinn(&self) -> Option<&quinn::Connection> {
        self.streams
            .as_ref()
            .map(|streams| streams.library().quinn())
    }
}

impl QuicConnection for QuinnConnection {
    fn protocol(&self) -> Option<Vec<u8>> {
        let data = self.quinn()?.handshake_data()?;
        data.downcast::<HandshakeData>().ok()?.protocol
    }
}

impl Connection for QuinnConnection {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        let Some(connecting) = &mut self.connecting else {
            let error = self.error.clone();
            let error = error.unwrap_or_else(|| TransportError::new("the handshake is over"));
            return Poll::Ready(Err(error));
        };
        let result = ready!(Pin::new(connecting).poll(cx));
        self.connecting = None;
        let library = match result {
            Ok(connection) => Native::new(connection),
            Err(error) => {
                let error = TransportError::new(error);
                self.error = Some(error.clone());
                return Poll::Ready(Err(error));
            }
        };
        let supports_datagrams = library.max_datagram_size().is_some();
        self.streams = Some(Streams::new(self.runtime.clone(), library));
        // `None`: none that we know.
        let version = self
            .protocol()
            .and_then(|protocol| Version::from_alpn(std::str::from_utf8(&protocol).ok()?));
        let transport_type = TransportType::Quic;
        Poll::Ready(Ok(Connected::new(
            version,
            transport_type,
            supports_datagrams,
        )))
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        match &mut self.streams {
            Some(streams) => streams.poll_input(cx),
            None => Poll::Pending,
        }
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        match &mut self.streams {
            Some(streams) => streams.handle_action(action.message),
            // Without a session, there is only one action. `quinn` tells the peer.
            None => self.connecting = None,
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.streams {
            Some(streams) => streams.poll_told(cx),
            None => Poll::Ready(()),
        }
    }

    fn error(&self) -> Option<TransportError> {
        let error = self.streams.as_ref().and_then(Streams::error);
        error.or(self.error.as_ref()).cloned()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        match &self.connecting {
            Some(connecting) => Some(connecting.remote_address()),
            None => self.quinn().map(quinn::Connection::remote_address),
        }
    }
}
