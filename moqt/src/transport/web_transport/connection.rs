//! One connection with a session of WebTransport, or with a native one.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use moqp::Timed;
use moqp::code::SessionCloseErrorCode;
use moqp::transport::{TransportAction, TransportInput};
use sansio::Protocol;

use super::http3::{Http3, Side};
use super::{ALPN, WebTransportError};
use crate::transport::quic::QuicConnection;
use crate::transport::{Connected, Connection};
use crate::{AsyncTimer, Runtime, TransportError};

/// How often a method goes on before it lets other tasks run.
const ROUNDS: usize = 64;

/// A connection of a [`WebTransport`](super::WebTransport), for one session.
///
/// If a client has chosen native QUIC, there is no HTTP/3 in it.
#[derive(Debug)]
pub struct WebTransportConnection<C: QuicConnection> {
    runtime: Arc<dyn Runtime>,
    quic: C,
    side: Option<Side>,
    /// `None`: before the handshake of QUIC, or native.
    http3: Option<Box<Http3>>,
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    timer_deadline: Option<Instant>,
    error: Option<TransportError>,
}

impl<C: QuicConnection> WebTransportConnection<C> {
    pub(super) fn new(runtime: Arc<dyn Runtime>, quic: C, side: Side) -> Self {
        Self {
            runtime,
            quic,
            side: Some(side),
            http3: None,
            timer: None,
            timer_deadline: None,
            error: None,
        }
    }

    /// Returns the connection of QUIC below, for example for its statistics.
    pub fn quic(&self) -> &C {
        &self.quic
    }

    fn carry(&mut self) {
        if let Some(http3) = &mut self.http3 {
            while let Some(action) = http3.poll_write() {
                let action = Timed::new(self.runtime.now(), action);
                self.quic.handle_write(action);
            }
        }
    }

    /// QUIC moves its packets. `false`: nothing has happened, and the task will be woken when
    /// something does.
    fn advance(&mut self, cx: &mut Context<'_>) -> bool {
        self.carry();
        let Some(http3) = &mut self.http3 else {
            return false;
        };
        if http3.is_over() {
            return false;
        }
        if let Poll::Ready(input) = self.quic.poll_read(cx) {
            let Ok(()) = http3.handle_read(input);
            return true;
        }
        http3.handle_quiet() || self.poll_timer(cx)
    }

    /// Returns whether the time of something has come.
    fn poll_timer(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(http3) = &mut self.http3 else {
            return false;
        };
        let Some(deadline) = http3.poll_timeout() else {
            return false;
        };
        let now = self.runtime.now();
        if deadline > now {
            let timer = self
                .timer
                .get_or_insert_with(|| self.runtime.new_timer(deadline));
            if self.timer_deadline != Some(deadline) {
                timer.as_mut().reset(deadline);
                self.timer_deadline = Some(deadline);
            }
            if timer.as_mut().poll(cx).is_pending() {
                return false;
            }
        }
        self.timer_deadline = None;
        let Ok(()) = http3.handle_timeout(now.max(deadline)); // The timer may be early.
        true
    }

    fn fail(&mut self, error: TransportError) -> Poll<Result<Connected, TransportError>> {
        self.error = Some(error.clone());
        Poll::Ready(Err(error))
    }
}

impl<C: QuicConnection> Connection for WebTransportConnection<C> {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        if self.http3.is_none() {
            let connected = std::task::ready!(self.quic.poll_connected(cx))?;
            let is_native = self.quic.protocol().as_deref() != Some(ALPN);
            match self.side.take() {
                Some(Side::Server(_)) if is_native => return Poll::Ready(Ok(connected)),
                Some(side) if !is_native => {
                    let http3 = Http3::new(self.runtime.now(), side, connected.supports_datagrams);
                    self.http3 = Some(Box::new(http3));
                }
                _ => return self.fail(TransportError::new(WebTransportError::NoHttp3)),
            }
        }
        for _ in 0..ROUNDS {
            let Some(http3) = &mut self.http3 else {
                break;
            };
            match http3.poll_event() {
                Some(Ok(connected)) => return Poll::Ready(Ok(connected)),
                Some(Err(error)) => return self.fail(TransportError::new(error)),
                None if http3.is_over() => {
                    let error = self.quic.error();
                    let error = error.unwrap_or_else(|| TransportError::new("QUIC has ended"));
                    return self.fail(error);
                }
                None => {}
            }
            if !self.advance(cx) {
                return Poll::Pending;
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        for _ in 0..ROUNDS {
            let Some(http3) = &mut self.http3 else {
                return self.quic.poll_read(cx);
            };
            if let Some(input) = http3.poll_read() {
                return Poll::Ready(Timed::new(self.runtime.now(), input));
            }
            if !self.advance(cx) {
                return Poll::Pending;
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        match &mut self.http3 {
            Some(http3) => {
                let Ok(()) = http3.handle_write(action);
                self.carry();
            }
            None => self.quic.handle_write(action),
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        for _ in 0..ROUNDS {
            if self.advance(cx) {
                continue;
            }
            return match &self.http3 {
                // The peer still reads why.
                Some(http3) if !http3.is_over() => Poll::Pending,
                _ => self.quic.poll_closed(cx),
            };
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn error(&self) -> Option<TransportError> {
        let http3 = self.http3.as_ref().and_then(|http3| http3.error());
        let error = http3.map(|error| TransportError::new(error.clone()));
        error
            .or_else(|| self.error.clone())
            .or_else(|| self.quic.error())
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.quic.remote_addr()
    }
}

/// QUIC would say that it ends with a code that means something else in HTTP/3.
impl<C: QuicConnection> Drop for WebTransportConnection<C> {
    fn drop(&mut self) {
        if let Some(http3) = &self.http3
            && !http3.is_over()
        {
            let end = TransportAction::CloseSession {
                code: SessionCloseErrorCode::new(super::http3::NO_ERROR),
                reason: String::new(),
            };
            self.quic.handle_write(Timed::new(self.runtime.now(), end));
        }
    }
}
