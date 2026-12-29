use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker, ready};
use std::time::Duration;

use bytes::{Buf, Bytes};
use moqp::{ResetStreamErrorCode, SessionCloseErrorCode};
use web_transport_quiche::kio::{Park, Waiter};
use web_transport_quiche::{
    Connection, RecvStream, SendStream as SessionSendStream, SessionError, StreamError, ez,
};
use web_transport_trait::poll;

use crate::TransportError;
use crate::transport::common::streams::{
    End, Later, Library, Network, ReadError, ReceiveStream, SendEnd, SendStream,
};
use crate::transport::web_transport::{Half, Opened, closed_by_http3, to_u32};

/// If the socket takes no packets, the peer will not be told.
const GIVE_UP: Duration = Duration::from_secs(1);

/// The code was not one of WebTransport.
const NO_CODE: u64 = ResetStreamErrorCode::INTERNAL_ERROR.0;

/// A session of `web-transport-quiche`.
pub(super) struct WebTransport {
    /// The connection of the session, for what WebTransport does not change.
    quiche: ez::Connection,
    session: Connection,
    /// The library does not say which ID a stream of the peer has.
    next_id: Arc<AtomicU64>,
}

impl fmt::Debug for WebTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebTransport")
            .field("stats", &self.quiche.stats())
            .finish_non_exhaustive()
    }
}

impl WebTransport {
    pub(super) fn new(quiche: ez::Connection, session: Connection) -> Self {
        Self {
            quiche,
            session,
            next_id: Arc::default(),
        }
    }

    pub(super) fn quiche(&self) -> &ez::Connection {
        &self.quiche
    }
}

type Send = Half<Sending<ez::SendStream>, Sending<SessionSendStream>>;
type Receive = Half<OpenedReceive, AcceptedReceive>;

impl Library for WebTransport {
    type Send = Send;
    type Receive = Receive;

    fn open_uni(&self) -> Later<Option<Send>> {
        let quiche = self.quiche.clone();
        Box::pin(async move {
            let stream = quiche.open_uni().await.ok()?;
            Some(Half::Opened(Opened::uni(Sending::new(stream))))
        })
    }

    fn open_bidi(&self) -> Later<Option<(Send, Receive)>> {
        let quiche = self.quiche.clone();
        Box::pin(async move {
            let (send, stream) = quiche.open_bi().await.ok()?;
            let send = Opened::bidi(Sending::new(send));
            let parked = Park::default();
            let receive = Opened::receive(OpenedReceive { stream, parked });
            Some((Half::Opened(send), Half::Opened(receive)))
        })
    }

    fn accept_uni(&self) -> Later<Option<Receive>> {
        let (session, next_id) = (self.session.clone(), self.next_id.clone());
        Box::pin(async move {
            let stream = session.accept_uni().await.ok()?;
            Some(Half::Accepted(AcceptedReceive::new(stream, &next_id)))
        })
    }

    fn accept_bidi(&self) -> Later<Option<(Send, Receive)>> {
        let (session, next_id) = (self.session.clone(), self.next_id.clone());
        Box::pin(async move {
            let (send, stream) = session.accept_bi().await.ok()?;
            let receive = AcceptedReceive::new(stream, &next_id);
            Some((Half::Accepted(Sending::new(send)), Half::Accepted(receive)))
        })
    }

    fn read_datagram(&self) -> Later<Option<Bytes>> {
        let session = self.session.clone();
        Box::pin(async move {
            loop {
                match session.read_datagram().await {
                    Ok(datagram) => return Some(datagram),
                    Err(SessionError::Unknown) => {} // Not for us.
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
                // `Local`: the peer has sent a capsule, and the library closes the
                // connection with the same code.
                SessionError::Remote(code, _) | SessionError::Local(code, _) => {
                    Some(SessionCloseErrorCode::new(u64::from(*code)))
                }
                SessionError::Connection(ez::ConnectionError::Remote(code, _)) => {
                    closed_by_http3(*code)
                }
                _ => None,
            };
            let error = TransportError::new(error);
            End { code, error }
        })
    }

    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        let sent = self.session.send_datagram(data);
        sent.map_err(TransportError::new)
    }

    fn max_datagram_size(&self) -> Option<usize> {
        // 0: the peer takes none.
        Some(self.session.max_datagram_size()).filter(|size| *size > 0)
    }

    /// A stream only takes what fits into the congestion window.
    fn network(&self) -> Option<Network> {
        None
    }

    fn set_send_window(&self, _: u64) {}

    /// It closes the connection of QUIC, with a code of WebTransport.
    fn close(&mut self, code: SessionCloseErrorCode, reason: &str) {
        self.session.close(to_u32(code.0), reason);
    }

    /// The library has no more to say than that all is over.
    fn has_told(&self) -> bool {
        self.quiche.poll_closed(&Waiter::noop()).is_ready()
    }

    fn patience(&self) -> Duration {
        GIVE_UP + 3 * self.quiche.stats().rtt.unwrap_or_default()
    }
}

// --- Sending

/// The two kinds of streams of the library: of QUIC, and of WebTransport. They have the same
/// methods, but codes of their own.
pub(super) trait Raw: std::marker::Send + 'static {
    fn poll_write(&mut self, waiter: &Waiter, data: &mut Bytes) -> Poll<Result<usize, SendEnd>>;
    fn poll_end(&mut self, waiter: &Waiter) -> Poll<SendEnd>;
    fn finish(&mut self);
    fn reset(&mut self, code: u64);
    fn set_priority(&mut self, number: i32);
}

fn end_of_quic(error: ez::StreamError) -> SendEnd {
    match error {
        ez::StreamError::Stop(code) => SendEnd::Stopped(code),
        ez::StreamError::Connection(_) => SendEnd::Lost,
        // We have reset it, or `quiche` has thrown it away: only the peer can cause that.
        ez::StreamError::Reset(_) | ez::StreamError::Closed => SendEnd::Stopped(NO_CODE),
    }
}

impl Raw for ez::SendStream {
    fn poll_write(&mut self, waiter: &Waiter, data: &mut Bytes) -> Poll<Result<usize, SendEnd>> {
        self.poll_write_buf(waiter, data).map_err(end_of_quic)
    }

    fn poll_end(&mut self, waiter: &Waiter) -> Poll<SendEnd> {
        let end = ready!(self.poll_closed(waiter));
        Poll::Ready(end.map_or_else(end_of_quic, |()| SendEnd::Sent))
    }

    fn finish(&mut self) {
        let _ = ez::SendStream::finish(self); // An error: it has ended already.
    }

    fn reset(&mut self, code: u64) {
        ez::SendStream::reset(self, code);
    }

    fn set_priority(&mut self, number: i32) {
        ez::SendStream::set_priority(self, number);
    }
}

fn end_of_session(error: StreamError) -> SendEnd {
    match error {
        StreamError::Stop(code) => SendEnd::Stopped(code.into()),
        StreamError::Session(_) => SendEnd::Lost,
        _ => SendEnd::Stopped(NO_CODE),
    }
}

impl Raw for SessionSendStream {
    fn poll_write(&mut self, waiter: &Waiter, data: &mut Bytes) -> Poll<Result<usize, SendEnd>> {
        let written = poll::SendStream::poll_write_buf(self, &mut waiter.context(), data);
        written.map_err(end_of_session)
    }

    fn poll_end(&mut self, waiter: &Waiter) -> Poll<SendEnd> {
        let end = ready!(poll::SendStream::poll_closed(self, &mut waiter.context()));
        Poll::Ready(end.map_or_else(end_of_session, |()| SendEnd::Sent))
    }

    fn finish(&mut self) {
        let _ = SessionSendStream::finish(self); // An error: it has ended already.
    }

    fn reset(&mut self, code: u64) {
        SessionSendStream::reset(self, to_u32(code));
    }

    fn set_priority(&mut self, number: i32) {
        SessionSendStream::set_priority(self, number);
    }
}

/// A stream remembers only one waker, for room and for its end alike. So there is one that
/// wakes both.
#[derive(Default)]
struct Both {
    write: Option<Waker>,
    end: Option<Waker>,
}

impl Wake for Both {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        for waker in [&self.write, &self.end].into_iter().flatten() {
            waker.wake_by_ref();
        }
    }
}

pub(super) struct Sending<S> {
    stream: S,
    both: Arc<Both>,
    /// Of `both`. The library forgets who waits when this is dropped.
    waiter: Waiter,
}

impl<S> fmt::Debug for Sending<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sending").finish_non_exhaustive()
    }
}

fn is_known(known: &Option<Waker>, waker: &Waker) -> bool {
    known.as_ref().is_some_and(|known| known.will_wake(waker))
}

impl<S> Sending<S> {
    fn new(stream: S) -> Self {
        let both = Arc::new(Both::default());
        let waiter = Waiter::new(both.clone().into());
        Self {
            stream,
            both,
            waiter,
        }
    }

    fn wait_with(&mut self, write: Option<Waker>, end: Option<Waker>) {
        self.both = Arc::new(Both { write, end });
        self.waiter = Waiter::new(self.both.clone().into());
    }
}

impl<S: Raw> SendStream for Sending<S> {
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd> {
        if !is_known(&self.both.end, cx.waker()) {
            self.wait_with(self.both.write.clone(), Some(cx.waker().clone()));
        }
        self.stream.poll_end(&self.waiter)
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        chunks: &mut [Bytes],
    ) -> Poll<Result<usize, SendEnd>> {
        if !is_known(&self.both.write, cx.waker()) {
            self.wait_with(Some(cx.waker().clone()), self.both.end.clone());
        }
        let mut total = 0;
        for chunk in chunks {
            while chunk.has_remaining() {
                match self.stream.poll_write(&self.waiter, chunk) {
                    Poll::Ready(Ok(written)) => total += written,
                    // The next call finds it again.
                    _ if total > 0 => return Poll::Ready(Ok(total)),
                    Poll::Ready(Err(end)) => return Poll::Ready(Err(end)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
        Poll::Ready(Ok(total))
    }

    fn finish(&mut self) {
        self.stream.finish();
    }

    fn reset(&mut self, code: u64) {
        self.stream.reset(code);
    }

    fn set_priority(&mut self, number: i32) {
        self.stream.set_priority(number);
    }
}

// --- Receiving

/// The other half of a stream that we have opened, with the codes of QUIC.
pub(super) struct OpenedReceive {
    stream: ez::RecvStream,
    /// The library forgets who waits when this is dropped.
    parked: Park,
}

impl fmt::Debug for OpenedReceive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stream.id().fmt(f)
    }
}

impl ReceiveStream for OpenedReceive {
    fn id(&self) -> u64 {
        self.stream.id().into()
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        let waiter = self.parked.hold(cx);
        let read = ready!(self.stream.poll_read_chunk(waiter, max_length));
        Poll::Ready(read.map_err(|error| match error {
            ez::StreamError::Reset(code) => ReadError::Reset(code),
            ez::StreamError::Connection(_) => ReadError::Lost,
            error => ReadError::Other(TransportError::new(error)),
        }))
    }

    fn stop(&mut self, code: u64) {
        self.stream.stop(code);
    }
}

/// A stream that the peer has opened.
pub(super) struct AcceptedReceive {
    stream: RecvStream,
    id: u64,
}

impl fmt::Debug for AcceptedReceive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AcceptedReceive").field(&self.id).finish()
    }
}

impl AcceptedReceive {
    fn new(stream: RecvStream, next_id: &AtomicU64) -> Self {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        Self { stream, id }
    }
}

impl ReceiveStream for AcceptedReceive {
    fn id(&self) -> u64 {
        self.id
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        let read = ready!(poll::RecvStream::poll_read_chunk(
            &mut self.stream,
            cx,
            max_length
        ));
        Poll::Ready(read.map_err(|error| match error {
            StreamError::Reset(code) => ReadError::Reset(code.into()),
            StreamError::InvalidReset(_) => ReadError::Reset(NO_CODE),
            StreamError::Session(_) => ReadError::Lost,
            error => ReadError::Other(TransportError::new(error)),
        }))
    }

    fn stop(&mut self, code: u64) {
        self.stream.stop(to_u32(code));
    }
}
