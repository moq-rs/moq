use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use moqp::{Timed, TransportAction, TransportInput, TransportType, Version};
use quinn::crypto::rustls::HandshakeData;
use quinn::{Connecting, Runtime};

use super::library::Native;
use crate::TransportError;
use crate::transport::common::guests::Guest;
use crate::transport::common::streams::{Library, Streams};
use crate::transport::{Connected, Connection};

/// A connection of a `QuinnTransport`. `quinn` moves its packets and keeps its time.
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

    /// For statistics. `None`: before the handshake.
    pub fn quinn(&self) -> Option<&quinn::Connection> {
        self.streams
            .as_ref()
            .map(|streams| streams.library().quinn())
    }
}

/// By ALPN.
type Protocol = Option<Vec<u8>>;

fn protocol(connection: &quinn::Connection) -> Protocol {
    let data = connection.handshake_data()?;
    data.downcast::<HandshakeData>().ok()?.protocol
}

impl QuinnConnection {
    /// Only the handshake of QUIC, and its protocol. `begin` goes on, or a layer on top.
    pub(in crate::transport) fn poll_quic(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(quinn::Connection, Protocol), TransportError>> {
        let Some(connecting) = &mut self.connecting else {
            let error = self.error.clone();
            let error = error.unwrap_or_else(|| TransportError::new("the handshake is over"));
            return Poll::Ready(Err(error));
        };
        let result = ready!(Pin::new(connecting).poll(cx));
        self.connecting = None;
        Poll::Ready(match result {
            Ok(connection) => {
                let protocol = protocol(&connection);
                Ok((connection, protocol))
            }
            Err(error) => {
                let error = TransportError::new(error);
                self.error = Some(error.clone());
                Err(error)
            }
        })
    }

    /// MOQT directly on QUIC.
    pub(in crate::transport) fn begin(
        &mut self,
        connection: quinn::Connection,
        protocol: Protocol,
    ) -> Connected {
        // `None`: none that we know.
        let version =
            protocol.and_then(|protocol| Version::from_alpn(std::str::from_utf8(&protocol).ok()?));
        let library = Native::new(connection);
        let supports_datagrams = library.max_datagram_size().is_some();
        self.streams = Some(Streams::new(self.runtime.clone(), library));
        Connected::new(version, TransportType::Quic, supports_datagrams)
    }
}

impl Connection for QuinnConnection {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        let (connection, protocol) = ready!(self.poll_quic(cx))?;
        Poll::Ready(Ok(self.begin(connection, protocol)))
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
}
