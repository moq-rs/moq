use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use moqp::{Timed, TransportAction, TransportInput, TransportType, Version};
use quinn::crypto::rustls::HandshakeData;
use quinn::{Connecting, Runtime};

use super::endpoint::Guest;
use super::streams::Streams;
use crate::transport::{Connected, Connection};
use crate::{AsyncTimer, TransportError};

/// `quinn` does not say when it has sent the end of a connection. So we look this often.
const LOOK: Duration = Duration::from_millis(1);

/// If the socket takes no packets, the peer will not be told.
const GIVE_UP: Duration = Duration::from_secs(1);

/// A connection of a `QuinnTransport`. `quinn` moves its packets and keeps its time.
#[derive(Debug)]
pub struct QuinnConnection {
    runtime: Arc<dyn Runtime>,
    /// Until the handshake is through.
    connecting: Option<Connecting>,
    /// From then on.
    streams: Option<Streams>,
    error: Option<TransportError>,
    /// When `poll_closed` looks again, and when it gives up.
    closing: Option<(Pin<Box<dyn AsyncTimer>>, Instant)>,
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
            closing: None,
            _guest: guest,
        }
    }

    /// For statistics. `None`: before the handshake.
    pub fn quinn(&self) -> Option<&quinn::Connection> {
        self.streams.as_ref().map(Streams::quinn)
    }
}

/// By ALPN. `None`: none that we know.
fn version(connection: &quinn::Connection) -> Option<Version> {
    let data = connection.handshake_data()?;
    let protocol = data.downcast::<HandshakeData>().ok()?.protocol?;
    Version::from_alpn(std::str::from_utf8(&protocol).ok()?)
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
        Poll::Ready(match result {
            Ok(connection) => {
                let supports_datagrams = connection.max_datagram_size().is_some();
                let version = version(&connection);
                self.streams = Some(Streams::new(self.runtime.clone(), connection));
                Ok(Connected::new(
                    version,
                    TransportType::Quic,
                    supports_datagrams,
                ))
            }
            Err(error) => {
                let error = TransportError::new(error);
                self.error = Some(error.clone());
                Err(error)
            }
        })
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
        if self.error().is_some() {
            return Poll::Ready(());
        }
        let runtime = &self.runtime;
        let (timer, give_up) = self.closing.get_or_insert_with(|| {
            let now = runtime.now();
            (runtime.new_timer(now + LOOK), now + GIVE_UP)
        });
        loop {
            ready!(timer.as_mut().poll(cx));
            let has_told = self.streams.as_ref().is_none_or(Streams::has_told);
            let now = runtime.now();
            if has_told || now >= *give_up {
                return Poll::Ready(());
            }
            timer.as_mut().reset(now + LOOK);
        }
    }

    fn error(&self) -> Option<TransportError> {
        let error = self.streams.as_ref().and_then(Streams::error);
        error.or(self.error.as_ref()).cloned()
    }
}
