//! One connection of `quiche`.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use moqp::code::SessionCloseErrorCode;
use moqp::transport::{TransportAction, TransportInput, TransportType};
use moqp::{Timed, Version};

use super::carrier::Carrier;
use super::endpoint::{EndpointRef, Guest};
use super::streams::Streams;
use crate::transport::quic::QuicConnection;
use crate::transport::{Connected, Connection};
use crate::{AsyncTimer, TransportError};

/// If the socket takes no packets, the peer will not be told.
const GIVE_UP: Duration = Duration::from_secs(1);

/// A connection of a [`QuicheTransport`](super::QuicheTransport).
///
/// It sends its packets itself, and keeps its time.
#[derive(Debug)]
pub struct QuicheConnection {
    endpoint: Arc<EndpointRef>,
    /// `None`: it is being dropped.
    carrier: Option<Box<Carrier>>,
    /// Since the handshake is through.
    streams: Option<Streams>,
    /// We have closed it, or the session knows that it has ended.
    is_over: bool,
    /// It has ended, but the session does not know yet: it gets the data first.
    end: Option<Option<SessionCloseErrorCode>>,
    error: Option<TransportError>,
    /// When `poll_closed` gives up.
    closing: Option<Pin<Box<dyn AsyncTimer>>>,
    _guest: Option<Guest>,
}

/// How often `poll_read` tries again before it lets other tasks run.
const ROUNDS: usize = 16;

/// NO_APPLICATION_PROTOCOL of TLS, in RFC 9001, 8.1.
const NO_APPLICATION_PROTOCOL: u64 = 0x178;

/// Why a connection has ended: the source of its [`TransportError`].
///
/// The source is a `quiche::Error` instead if the peer broke the rules or has a wrong certificate,
/// and an [`io::Error`](std::io::Error) if the socket has failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectionError {
    /// The peer has closed the connection.
    #[error("the peer closed it with the code {code:#x} of {} ({reason:?})", if *.is_app { "the application" } else { "QUIC" })]
    ClosedByPeer {
        /// Whether the application has closed it, and not QUIC. Then `code` belongs to MOQT, or to
        /// HTTP/3 below WebTransport.
        is_app: bool,
        /// The code of the peer.
        code: u64,
        /// The reason of the peer, which may be empty.
        reason: String,
    },
    /// Nothing has come from the peer for too long.
    #[error("nothing came from the peer for too long")]
    TimedOut,
    /// The two sides have no version of MOQT in common.
    #[error("both sides have no version of MOQT in common")]
    NoCommonVersion,
    /// The connection has ended, and nobody has said why.
    #[error("it has ended without a reason")]
    Ended,
}

fn why(quiche: &quiche::Connection) -> (Option<SessionCloseErrorCode>, ConnectionError) {
    if let Some(error) = quiche.peer_error() {
        let code = error.error_code;
        if !error.is_app && code == NO_APPLICATION_PROTOCOL {
            return (None, ConnectionError::NoCommonVersion);
        }
        let lost = ConnectionError::ClosedByPeer {
            is_app: error.is_app,
            code,
            reason: String::from_utf8_lossy(&error.reason).into_owned(),
        };
        (error.is_app.then(|| SessionCloseErrorCode::new(code)), lost)
    } else if quiche.is_timed_out() {
        (None, ConnectionError::TimedOut)
    } else {
        (None, ConnectionError::Ended)
    }
}

impl QuicheConnection {
    pub(super) fn new(
        endpoint: Arc<EndpointRef>,
        carrier: Box<Carrier>,
        guest: Option<Guest>,
    ) -> Self {
        Self {
            endpoint,
            carrier: Some(carrier),
            streams: None,
            is_over: false,
            end: None,
            error: None,
            closing: None,
            _guest: guest,
        }
    }

    /// Returns the connection of `quiche`, for example for its statistics.
    pub fn quiche(&self) -> Option<&quiche::Connection> {
        self.carrier.as_ref().map(|carrier| &carrier.quiche)
    }

    /// Notices when the connection is lost. The session gets what is here before it learns
    /// of that.
    fn check_end(&mut self) {
        let Some(carrier) = &mut self.carrier else {
            return;
        };
        let quiche = &mut carrier.quiche;
        let has_ended = carrier.error.is_some() || quiche.is_draining() || quiche.is_closed();
        if self.is_over || self.end.is_some() || !has_ended {
            return;
        }
        let (code, lost) = why(quiche);
        let error = carrier.error.clone();
        let error = error.unwrap_or_else(|| TransportError::new(lost));
        log::debug!("the connection has ended: {error}");
        self.error = Some(error);
        self.end = Some(code);
        if let Some(streams) = &mut self.streams {
            streams.read_the_rest(quiche);
        }
    }

    fn close(&mut self, code: u64, reason: &[u8]) {
        self.is_over = true;
        if let Some(carrier) = &mut self.carrier {
            // An error: it has ended already.
            let _ = carrier.quiche.close(true, code, reason);
        }
    }
}

impl Connection for QuicheConnection {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        loop {
            self.check_end();
            if let Some(error) = &self.error {
                return Poll::Ready(Err(error.clone()));
            }
            let Some(carrier) = &mut self.carrier else {
                return Poll::Pending;
            };
            if self.streams.is_none() && carrier.quiche.is_established() {
                let quiche = &mut carrier.quiche;
                if quiche.application_proto().is_empty() {
                    // `quiche` leaves that to us.
                    let _ = quiche.close(false, NO_APPLICATION_PROTOCOL, b"");
                    self.is_over = true;
                    let error = TransportError::new(ConnectionError::NoCommonVersion);
                    self.error = Some(error.clone());
                    return Poll::Ready(Err(error));
                }
                let version = std::str::from_utf8(quiche.application_proto()).ok();
                let version = version.and_then(Version::from_alpn);
                let supports_datagrams = quiche.dgram_max_writable_len().is_some();
                self.streams = Some(Streams::new(quiche));
                carrier.keep_alive();
                return Poll::Ready(Ok(Connected::new(
                    version,
                    TransportType::Quic,
                    supports_datagrams,
                )));
            }
            carrier.send(cx);
            if !carrier.poll(cx) {
                return Poll::Pending;
            }
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        if self.is_over {
            return Poll::Pending; // Nothing comes any more.
        }
        for _ in 0..ROUNDS {
            let (Some(carrier), Some(streams)) = (&mut self.carrier, &mut self.streams) else {
                return Poll::Pending;
            };
            let quiche = &mut carrier.quiche;
            let input = streams.poll_input(quiche).or_else(|| {
                // What the session writes now fills the same packets.
                streams.write(quiche);
                streams.poll_input(quiche)
            });
            let now = self.endpoint.runtime.now();
            if let Some(input) = input {
                return Poll::Ready(Timed::new(now, input));
            }
            if let Some(code) = self.end.take() {
                self.is_over = true;
                let end = TransportInput::SessionEnd { code };
                return Poll::Ready(Timed::new(now, end));
            }
            // There may be more to write when this has left.
            let mut goes_on = carrier.send(cx) && streams.on_sent(carrier.take_sent());
            if carrier.receive(cx) {
                streams.on_packets(&mut carrier.quiche);
                goes_on = true;
            }
            if carrier.poll_timer(cx) {
                streams.update(&mut carrier.quiche);
                goes_on = true;
            }
            self.check_end();
            if !goes_on && self.end.is_none() {
                return Poll::Pending;
            }
        }
        // Now it is the turn of the other tasks.
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        if self.is_over {
            return;
        }
        match action.message {
            TransportAction::CloseSession { code, reason } => {
                self.close(code.0, reason.as_bytes());
            }
            action => {
                if let (Some(carrier), Some(streams)) = (&mut self.carrier, &mut self.streams) {
                    streams.handle_action(&mut carrier.quiche, action);
                }
            }
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some(carrier) = &mut self.carrier else {
            return Poll::Ready(());
        };
        if carrier.send(cx) {
            return Poll::Ready(());
        }
        let runtime = &self.endpoint.runtime;
        let timer = self
            .closing
            .get_or_insert_with(|| runtime.new_timer(runtime.now() + GIVE_UP));
        timer.as_mut().poll(cx)
    }

    fn error(&self) -> Option<TransportError> {
        self.error.clone()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        let mut paths = self.quiche()?.path_stats();
        paths.find(|path| path.active).map(|path| path.peer_addr)
    }
}

impl QuicConnection for QuicheConnection {
    fn protocol(&self) -> Option<Vec<u8>> {
        let protocol = self.quiche()?.application_proto();
        (!protocol.is_empty()).then(|| protocol.to_vec())
    }
}

impl Drop for QuicheConnection {
    fn drop(&mut self) {
        if let Some(carrier) = self.carrier.take() {
            self.endpoint.say_farewell(carrier);
        }
    }
}
