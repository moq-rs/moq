use std::fmt;
use std::pin::pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use moqp::{ResetStreamErrorCode, SessionCloseErrorCode};
use quinn::ConnectionError;
use web_transport_quinn::{
    RecvStream, Session, SessionError, StoppedError, WebTransportError, WriteError,
};

use crate::TransportError;
use crate::transport::common::streams::{
    End, Later, Library, Network, ReadError, ReceiveStream, SendEnd, SendStream,
};
use crate::transport::quic::quinn::library::{Sending, network};
use crate::transport::web_transport::{Half, Opened, closed_by_http3, to_u32};

/// If the socket takes no packets, the peer will not be told.
const GIVE_UP: Duration = Duration::from_secs(1);

/// A session of `web-transport-quinn`.
pub(super) struct WebTransport {
    /// The connection of the session, for what WebTransport does not change.
    quinn: quinn::Connection,
    session: Session,
}

impl fmt::Debug for WebTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.quinn.fmt(f)
    }
}

impl WebTransport {
    pub(super) fn new(quinn: quinn::Connection, session: Session) -> Self {
        Self { quinn, session }
    }

    pub(super) fn quinn(&self) -> &quinn::Connection {
        &self.quinn
    }
}

type Send = Half<Sending, Accepted>;
type Receive = Half<quinn::RecvStream, RecvStream>;

impl Library for WebTransport {
    type Send = Send;
    type Receive = Receive;

    fn open_uni(&self) -> Later<Option<Send>> {
        let quinn = self.quinn.clone();
        Box::pin(async move {
            let stream = quinn.open_uni().await.ok()?;
            Some(Half::Opened(Opened::uni(Sending::new(stream))))
        })
    }

    fn open_bidi(&self) -> Later<Option<(Send, Receive)>> {
        let quinn = self.quinn.clone();
        Box::pin(async move {
            let (send, receive) = quinn.open_bi().await.ok()?;
            let send = Opened::bidi(Sending::new(send));
            let receive = Opened::receive(receive);
            Some((Half::Opened(send), Half::Opened(receive)))
        })
    }

    fn accept_uni(&self) -> Later<Option<Receive>> {
        let session = self.session.clone();
        Box::pin(async move { session.accept_uni().await.ok().map(Half::Accepted) })
    }

    fn accept_bidi(&self) -> Later<Option<(Send, Receive)>> {
        let session = self.session.clone();
        Box::pin(async move {
            let (send, receive) = session.accept_bi().await.ok()?;
            let send = Half::Accepted(Accepted::new(send));
            Some((send, Half::Accepted(receive)))
        })
    }

    fn read_datagram(&self) -> Later<Option<Bytes>> {
        let session = self.session.clone();
        Box::pin(async move {
            loop {
                match session.read_datagram().await {
                    Ok(datagram) => return Some(datagram),
                    // Not for us.
                    Err(SessionError::WebTransportError(WebTransportError::UnknownSession)) => {}
                    Err(_) => return None,
                }
            }
        })
    }

    fn closed(&self) -> Later<End> {
        let session = self.session.clone();
        Box::pin(async move {
            let error = session.closed().await;
            let code = match &error {
                SessionError::WebTransportError(WebTransportError::Closed(code, _)) => {
                    Some(SessionCloseErrorCode::new(u64::from(*code)))
                }
                SessionError::ConnectionError(ConnectionError::ApplicationClosed(close)) => {
                    closed_by_http3(close.error_code.into_inner())
                }
                _ => None,
            };
            let error = TransportError::new(error);
            End { code, error }
        })
    }

    /// If there is no room, the oldest ones go. They are the least useful.
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        let sent = self.session.send_datagram(data);
        sent.map_err(TransportError::new)
    }

    fn max_datagram_size(&self) -> Option<usize> {
        // 0: the peer takes none.
        Some(self.session.max_datagram_size()).filter(|size| *size > 0)
    }

    fn network(&self) -> Option<Network> {
        Some(network(&self.quinn))
    }

    fn set_send_window(&self, bytes: u64) {
        self.quinn.set_send_window(bytes);
    }

    /// It sends the code in a capsule, on the stream of the CONNECT request. Then the peer
    /// closes the connection, or the library does it after 3 round trips.
    fn close(&mut self, code: SessionCloseErrorCode, reason: &str) {
        // The capsule must not wait for data.
        self.quinn.set_send_window(u64::MAX);
        self.session.close(to_u32(code.0), reason.as_bytes());
    }

    fn has_told(&self) -> bool {
        self.quinn.close_reason().is_some()
    }

    fn patience(&self) -> Duration {
        GIVE_UP + 3 * self.quinn.rtt()
    }
}

/// The sending half of a stream that the peer has opened.
pub(super) struct Accepted {
    stream: web_transport_quinn::SendStream,
    end: Option<Later<Result<Option<u32>, StoppedError>>>,
}

impl fmt::Debug for Accepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stream.fmt(f)
    }
}

impl Accepted {
    fn new(stream: web_transport_quinn::SendStream) -> Self {
        let end = Some(Box::pin(stream.stopped()) as _);
        Self { stream, end }
    }
}

/// The code was not one of WebTransport.
const NO_CODE: SendEnd = SendEnd::Stopped(ResetStreamErrorCode::INTERNAL_ERROR.0);

impl SendStream for Accepted {
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd> {
        let Some(end) = &mut self.end else {
            return Poll::Pending;
        };
        let end = ready!(end.as_mut().poll(cx));
        self.end = None;
        Poll::Ready(match end {
            Ok(None) => SendEnd::Acknowledged,
            Ok(Some(code)) => SendEnd::Stopped(code.into()),
            Err(StoppedError::InvalidCode(_)) => NO_CODE,
            Err(StoppedError::SessionError(_)) => SendEnd::Lost,
        })
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        chunks: &mut [Bytes],
    ) -> Poll<Result<usize, SendEnd>> {
        // `quinn` knows who waits for room, also without the future.
        let written = ready!(pin!(self.stream.write_chunks(chunks)).poll(cx));
        Poll::Ready(match written {
            Ok(written) => Ok(written.bytes),
            Err(WriteError::Stopped(code)) => Err(SendEnd::Stopped(code.into())),
            Err(WriteError::InvalidStopped(_)) => Err(NO_CODE),
            Err(WriteError::ClosedStream) => Err(SendEnd::Sent),
            Err(WriteError::SessionError(_)) => Err(SendEnd::Lost),
        })
    }

    // Errors: it has ended already.

    fn finish(&mut self) {
        let _ = self.stream.finish();
    }

    fn reset(&mut self, code: u64) {
        let _ = self.stream.reset(to_u32(code));
    }

    fn set_priority(&mut self, number: i32) {
        let _ = self.stream.set_priority(number);
    }
}

impl ReceiveStream for RecvStream {
    fn id(&self) -> u64 {
        quinn::VarInt::from(self.quic_id()).into_inner()
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        let read = ready!(pin!(self.read_chunk(max_length, true)).poll(cx));
        Poll::Ready(match read {
            Ok(chunk) => Ok(chunk.map(|chunk| chunk.bytes)),
            Err(web_transport_quinn::ReadError::Reset(code)) => Err(ReadError::Reset(code.into())),
            Err(web_transport_quinn::ReadError::InvalidReset(_)) => {
                Err(ReadError::Reset(ResetStreamErrorCode::INTERNAL_ERROR.0))
            }
            Err(web_transport_quinn::ReadError::SessionError(_)) => Err(ReadError::Lost),
            Err(error) => Err(ReadError::Other(TransportError::new(error))),
        })
    }

    fn stop(&mut self, code: u64) {
        let _ = RecvStream::stop(self, to_u32(code));
    }
}
