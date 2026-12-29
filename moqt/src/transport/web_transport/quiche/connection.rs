use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use moqp::{Timed, TransportAction, TransportInput, Version};
use tokio::runtime::Handle;
use web_transport_proto::{ConnectRequest, ConnectResponse};
use web_transport_quiche::ez::{self, ClientBuilder, Incoming};
use web_transport_quiche::h3::Request;
use web_transport_quiche::http::StatusCode;

use super::library::WebTransport;
use crate::transport::common::guests::Guest;
use crate::transport::common::streams::Streams;
use crate::transport::web_transport::{Answer, Handshake, choose, refused, uri};
use crate::transport::{Connected, Connection};
use crate::{Runtime, TransportError};

pub(super) enum Begin {
    Client {
        builder: Box<ClientBuilder>,
        remote: SocketAddr,
        request: Box<ConnectRequest>,
    },
    Server {
        incoming: Box<Incoming>,
        versions: Arc<[Version]>,
    },
}

/// A connection of a `QuicheWebTransport`.
pub struct QuicheWebTransportConnection {
    /// With that of QUIC.
    handshake: Option<Handshake<WebTransport>>,
    /// After the handshake.
    streams: Option<Streams<WebTransport>>,
    error: Option<TransportError>,
    _guest: Option<Guest>,
}

impl fmt::Debug for QuicheWebTransportConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicheWebTransportConnection")
            .field("streams", &self.streams)
            .finish_non_exhaustive()
    }
}

impl QuicheWebTransportConnection {
    pub(super) fn new(runtime: Arc<dyn Runtime>, begin: Begin, guest: Option<Guest>) -> Self {
        let handshake = match begin {
            Begin::Client {
                builder,
                remote,
                request,
            } => Handshake::new(runtime, connect(*builder, remote, *request)),
            Begin::Server { incoming, versions } => {
                Handshake::new(runtime, accept(*incoming, versions))
            }
        };
        Self {
            handshake: Some(handshake),
            streams: None,
            error: None,
            _guest: guest,
        }
    }

    /// For statistics. `None`: before the handshake.
    pub fn quiche(&self) -> Option<&ez::Connection> {
        let streams = self.streams.as_ref();
        streams.map(|streams| streams.library().quiche())
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        // The library panics without it.
        Handle::try_current().map_err(TransportError::new)?;
        let Some(handshake) = &mut self.handshake else {
            return Poll::Pending;
        };
        let (connected, streams) = ready!(handshake.poll(cx))?;
        self.streams = Some(streams);
        Poll::Ready(Ok(connected))
    }
}

async fn connect(
    builder: ClientBuilder,
    remote: SocketAddr,
    request: ConnectRequest,
) -> Result<Answer<WebTransport>, TransportError> {
    let host = remote.ip().to_string(); // It has no method that takes an address.
    let connecting = builder.connect(&host, remote.port()).await;
    let connecting = connecting.map_err(TransportError::new)?;
    let quiche = connecting.established().await;
    let quiche = quiche.map_err(TransportError::new)?;
    let session = web_transport_quiche::Connection::connect(quiche.clone(), request).await;
    let session = session.map_err(TransportError::new)?;
    Ok(Answer {
        // `None`: it has chosen none.
        version: session.protocol().and_then(Version::from_alpn),
        library: WebTransport::new(quiche, session),
        uri: None,
    })
}

async fn accept(
    incoming: Incoming,
    versions: Arc<[Version]>,
) -> Result<Answer<WebTransport>, TransportError> {
    let quiche = incoming.accept().await.map_err(TransportError::new)?;
    let request = Request::accept(quiche.clone()).await;
    let request = request.map_err(TransportError::new)?;
    let (Some(version), Some(uri)) = (choose(&request, &versions), uri(&request)) else {
        let rejected = request.reject(StatusCode::BAD_REQUEST).await;
        rejected.map_err(TransportError::new)?;
        return Err(refused());
    };
    let response = ConnectResponse::default().with_protocol(version.alpn());
    let session = request.respond(response).await;
    let session = session.map_err(TransportError::new)?;
    Ok(Answer {
        library: WebTransport::new(quiche, session),
        version: Some(version),
        uri: Some(uri),
    })
}

impl Connection for QuicheWebTransportConnection {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        let result = ready!(self.poll_handshake(cx));
        // If it has failed, the connection goes with it.
        self.handshake = None;
        if let Err(error) = &result {
            self.error = Some(error.clone());
        }
        Poll::Ready(result)
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        match &mut self.streams {
            Some(streams) => streams.poll_input(cx),
            None => Poll::Pending, // The handshake says what is wrong.
        }
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        match &mut self.streams {
            Some(streams) => streams.handle_action(action.message),
            // Without a session, there is only one action. The library tells the peer.
            None => self.handshake = None,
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
