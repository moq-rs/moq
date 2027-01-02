//! MOQT on the async streams of `quinn`.

use std::fmt;
use std::pin::pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use moqp::code::SessionCloseErrorCode;
use quinn::{ConnectionError, RecvStream, StoppedError, VarInt, WriteError};

use crate::TransportError;
use crate::transport::common::streams::{
    End, Later, Library, Network, ReadError, ReceiveStream, SendEnd, SendStream,
};

/// If the socket takes no packets, the peer will not be told.
const GIVE_UP: Duration = Duration::from_secs(1);

/// A connection of `quinn` with MOQT directly on it.
#[derive(Debug)]
pub(super) struct Native {
    quinn: quinn::Connection,
    /// Packets that were sent before we have closed it.
    sent: u64,
    /// It had ended before that, so nothing will be sent.
    had_ended: bool,
}

impl Native {
    pub(super) fn new(quinn: quinn::Connection) -> Self {
        Self {
            quinn,
            sent: 0,
            had_ended: false,
        }
    }

    pub(super) fn quinn(&self) -> &quinn::Connection {
        &self.quinn
    }
}

impl Library for Native {
    type Send = Sending;
    type Receive = RecvStream;

    fn open_uni(&self) -> Later<Option<Sending>> {
        let quinn = self.quinn.clone();
        Box::pin(async move { quinn.open_uni().await.ok().map(Sending::new) })
    }

    fn open_bidi(&self) -> Later<Option<(Sending, RecvStream)>> {
        let quinn = self.quinn.clone();
        Box::pin(async move {
            let (send, receive) = quinn.open_bi().await.ok()?;
            Some((Sending::new(send), receive))
        })
    }

    fn accept_uni(&self) -> Later<Option<RecvStream>> {
        let quinn = self.quinn.clone();
        Box::pin(async move { quinn.accept_uni().await.ok() })
    }

    fn accept_bidi(&self) -> Later<Option<(Sending, RecvStream)>> {
        let quinn = self.quinn.clone();
        Box::pin(async move {
            let (send, receive) = quinn.accept_bi().await.ok()?;
            Some((Sending::new(send), receive))
        })
    }

    fn read_datagram(&self) -> Later<Option<Bytes>> {
        let quinn = self.quinn.clone();
        Box::pin(async move { quinn.read_datagram().await.ok() })
    }

    fn closed(&self) -> Later<End> {
        let quinn = self.quinn.clone();
        Box::pin(async move {
            let error = quinn.closed().await;
            let code = match &error {
                ConnectionError::ApplicationClosed(close) => {
                    Some(SessionCloseErrorCode::new(close.error_code.into_inner()))
                }
                _ => None,
            };
            let error = TransportError::new(error);
            End { code, error }
        })
    }

    /// If there is no room, the oldest ones go. They are the least useful.
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        self.quinn.send_datagram(data).map_err(TransportError::new)
    }

    fn max_datagram_size(&self) -> Option<usize> {
        self.quinn.max_datagram_size()
    }

    fn network(&self) -> Network {
        network(&self.quinn)
    }

    fn set_send_window(&self, bytes: u64) {
        self.quinn.set_send_window(bytes);
    }

    fn close(&mut self, code: SessionCloseErrorCode, reason: &str) {
        self.had_ended = self.quinn.close_reason().is_some();
        self.sent = self.quinn.stats().udp_tx.datagrams;
        self.quinn.close(to_var_int(code.0), reason.as_bytes());
    }

    fn has_told(&self) -> bool {
        self.had_ended || self.quinn.stats().udp_tx.datagrams > self.sent
    }

    fn patience(&self) -> Duration {
        GIVE_UP
    }
}

fn network(quinn: &quinn::Connection) -> Network {
    let congestion = quinn.congestion_state();
    let window = congestion.window();
    let threshold = congestion.metrics().ssthresh;
    Network {
        window,
        is_slow_start: threshold.is_none_or(|bytes| window < bytes),
        rtt: quinn.rtt(),
    }
}

fn to_var_int(code: u64) -> VarInt {
    VarInt::from_u64(code).unwrap_or(VarInt::MAX)
}

/// `quinn` forgets who waits for the end of a stream if the future goes.
pub(super) struct Sending {
    stream: quinn::SendStream,
    end: Option<Later<Result<Option<VarInt>, StoppedError>>>,
}

impl fmt::Debug for Sending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stream.fmt(f)
    }
}

impl Sending {
    fn new(stream: quinn::SendStream) -> Self {
        let end = Some(Box::pin(stream.stopped()) as _);
        Self { stream, end }
    }
}

impl SendStream for Sending {
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd> {
        let Some(end) = &mut self.end else {
            return Poll::Pending;
        };
        let end = ready!(end.as_mut().poll(cx));
        self.end = None;
        Poll::Ready(match end {
            Ok(None) => SendEnd::Acknowledged,
            Ok(Some(code)) => SendEnd::Stopped(code.into_inner()),
            Err(_) => SendEnd::Lost,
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
            Err(WriteError::Stopped(code)) => Err(SendEnd::Stopped(code.into_inner())),
            Err(WriteError::ClosedStream) => Err(SendEnd::Sent),
            Err(_) => Err(SendEnd::Lost),
        })
    }

    // Errors: it has ended already.

    fn finish(&mut self) {
        let _ = self.stream.finish();
    }

    fn reset(&mut self, code: u64) {
        let _ = self.stream.reset(to_var_int(code));
    }

    fn set_priority(&mut self, number: i32) {
        let _ = self.stream.set_priority(number);
    }
}

impl ReceiveStream for RecvStream {
    fn id(&self) -> u64 {
        VarInt::from(self.id()).into_inner()
    }

    /// `received_reset` would also wake us, but until version 0.11.12, `quinn` never forgets
    /// its waker if the rest is read without a pause.
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        let read = ready!(pin!(self.read_chunk(max_length, true)).poll(cx));
        Poll::Ready(match read {
            Ok(chunk) => Ok(chunk.map(|chunk| chunk.bytes)),
            Err(quinn::ReadError::Reset(code)) => Err(ReadError::Reset(code.into_inner())),
            Err(quinn::ReadError::ConnectionLost(_)) => Err(ReadError::Lost),
            Err(error) => Err(ReadError::Other(TransportError::new(error))),
        })
    }

    fn stop(&mut self, code: u64) {
        let _ = RecvStream::stop(self, to_var_int(code));
    }
}
