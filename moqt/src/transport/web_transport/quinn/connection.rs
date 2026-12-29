use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use moqp::{Timed, TransportAction, TransportInput, TransportType, Version};
use web_transport_proto::{ConnectRequest, ConnectResponse};
use web_transport_quinn::http::StatusCode;
use web_transport_quinn::{Request, Session};

use super::library::WebTransport;
use crate::transport::quic::quinn::QuinnConnection;
use crate::transport::streams::{Later, Library, Streams};
use crate::transport::web_transport::{ALPN, HANDSHAKE, choose, uri};
use crate::transport::{Connected, Connection};
use crate::{AsyncTimer, MoQUri, Runtime, TransportError};

/// Who begins.
#[derive(Debug)]
pub(super) enum Side {
    Client(Box<ConnectRequest>),
    Server(Arc<[Version]>),
}

/// What HTTP/3 has settled.
struct Answer {
    library: WebTransport,
    version: Option<Version>,
    uri: Option<MoQUri>,
}

/// SETTINGS, and CONNECT with its answer.
struct Handshake {
    answer: Later<Result<Answer, TransportError>>,
    timer: Pin<Box<dyn AsyncTimer>>,
}

/// A connection of a `QuinnWebTransport`.
pub struct QuinnWebTransportConnection {
    runtime: Arc<dyn Runtime>,
    side: Option<Side>,
    /// Begins as QUIC. A client that wants it native stays here.
    quic: QuinnConnection,
    handshake: Option<Handshake>,
    /// After the handshake.
    streams: Option<Streams<WebTransport>>,
    error: Option<TransportError>,
}

impl fmt::Debug for QuinnWebTransportConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuinnWebTransportConnection")
            .field("quic", &self.quic)
            .field("streams", &self.streams)
            .finish_non_exhaustive()
    }
}

impl QuinnWebTransportConnection {
    pub(super) fn new(runtime: Arc<dyn Runtime>, quic: QuinnConnection, side: Side) -> Self {
        Self {
            runtime,
            side: Some(side),
            quic,
            handshake: None,
            streams: None,
            error: None,
        }
    }

    /// For statistics. `None`: before the handshake.
    pub fn quinn(&self) -> Option<&quinn::Connection> {
        match &self.streams {
            Some(streams) => Some(streams.library().quinn()),
            None => self.quic.quinn(),
        }
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        if self.handshake.is_none() {
            let (connection, protocol) = ready!(self.quic.poll_quic(cx))?;
            let is_native = protocol.as_deref() != Some(ALPN.as_bytes());
            let side = match self.side.take() {
                Some(Side::Server(_)) if is_native => {
                    return Poll::Ready(Ok(self.quic.begin(connection, protocol)));
                }
                Some(side) if !is_native => side,
                _ => return Poll::Ready(Err(TransportError::new("the server has no HTTP/3"))),
            };
            // The library panics without one.
            if quinn::default_runtime().is_none() {
                let error = "`web-transport-quinn` finds no runtime: it knows `tokio` and `smol`";
                return Poll::Ready(Err(TransportError::new(error)));
            }
            let answer: Later<_> = match side {
                Side::Client(request) => Box::pin(connect(connection, *request)),
                Side::Server(versions) => Box::pin(accept(connection, versions)),
            };
            let deadline = self.runtime.now() + HANDSHAKE;
            let timer = self.runtime.new_timer(deadline);
            self.handshake = Some(Handshake { answer, timer });
        }
        let Some(handshake) = &mut self.handshake else {
            return Poll::Pending;
        };
        let answer = match handshake.answer.as_mut().poll(cx) {
            Poll::Ready(answer) => answer?,
            Poll::Pending => {
                ready!(handshake.timer.as_mut().poll(cx));
                let error = "the peer takes too long for WebTransport";
                return Poll::Ready(Err(TransportError::new(error)));
            }
        };
        let supports_datagrams = answer.library.max_datagram_size().is_some();
        let transport_type = TransportType::WebTransport;
        let mut connected = Connected::new(answer.version, transport_type, supports_datagrams);
        connected.uri = answer.uri;
        self.streams = Some(Streams::new(self.runtime.clone(), answer.library));
        Poll::Ready(Ok(connected))
    }
}

async fn connect(
    quinn: quinn::Connection,
    request: ConnectRequest,
) -> Result<Answer, TransportError> {
    let session = Session::connect(quinn.clone(), request).await;
    let session = session.map_err(TransportError::new)?;
    Ok(Answer {
        // `None`: it has chosen none.
        version: session.protocol().and_then(Version::from_alpn),
        library: WebTransport::new(quinn, session),
        uri: None,
    })
}

async fn accept(
    quinn: quinn::Connection,
    versions: Arc<[Version]>,
) -> Result<Answer, TransportError> {
    let request = Request::accept(quinn.clone()).await;
    let request = request.map_err(TransportError::new)?;
    let (Some(version), Some(uri)) = (choose(&request, &versions), uri(&request)) else {
        // There cannot be a session, so the client may as well learn it here.
        let rejected = request.reject(StatusCode::BAD_REQUEST).await;
        rejected.map_err(TransportError::new)?;
        let error = "the client offers no version of MOQT that we have";
        return Err(TransportError::new(error));
    };
    let response = ConnectResponse::default().with_protocol(version.alpn());
    let session = request.respond(response).await;
    let session = session.map_err(TransportError::new)?;
    Ok(Answer {
        library: WebTransport::new(quinn, session),
        version: Some(version),
        uri: Some(uri),
    })
}

impl Connection for QuinnWebTransportConnection {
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
            None => self.quic.poll_read(cx),
        }
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        match &mut self.streams {
            Some(streams) => streams.handle_action(action.message),
            None => {
                // Without a session, there is only one action. `quinn` tells the peer.
                self.handshake = None;
                self.quic.handle_write(action);
            }
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.streams {
            Some(streams) => streams.poll_told(cx),
            None => self.quic.poll_closed(cx),
        }
    }

    fn error(&self) -> Option<TransportError> {
        let error = self.streams.as_ref().and_then(Streams::error);
        let error = error.or(self.error.as_ref()).cloned();
        error.or_else(|| self.quic.error())
    }
}
