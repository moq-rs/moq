use std::sync::Arc;
use std::task::{Context, Poll};

use moqp::{Timed, TransportAction, TransportInput, TransportType};
use quinn_proto::ConnectionHandle;

use super::endpoint::{EndpointRef, Mailbox, Parts};
use super::sans_io::SansIoConnection;
use crate::TransportError;
use crate::runtime::Alarm;
use crate::transport::{Connected, Connection};

/// A connection of a `QuinnTransport`. It gets its packets from there and sends through
/// it, and has a timer of its own.
#[derive(Debug)]
pub struct QuinnConnection {
    endpoint: Arc<EndpointRef>,
    handle: ConnectionHandle,
    mailbox: Arc<Mailbox>,
    /// `None`: only in `drop`.
    connection: Option<SansIoConnection>,
    alarm: Alarm,
    /// For `EndpointRef::poll_sent`.
    last_packet: u64,
    /// There was no room for a packet, so there may be more.
    is_blocked: bool,
    /// The endpoint does not know this connection any more.
    is_forgotten: bool,
}

impl QuinnConnection {
    pub(super) fn new(endpoint: Arc<EndpointRef>, parts: Parts) -> Self {
        Self {
            endpoint,
            handle: parts.handle,
            mailbox: parts.mailbox,
            connection: Some(parts.connection),
            alarm: Alarm::default(),
            last_packet: 0,
            is_blocked: false,
            is_forgotten: false,
        }
    }

    /// For statistics.
    pub fn quinn(&self) -> &quinn_proto::Connection {
        self.connection().quinn()
    }

    fn connection(&self) -> &SansIoConnection {
        self.connection.as_ref().expect("it is there until the end")
    }

    /// Everything but the inputs. `false`: there was nothing to do, and something will
    /// wake the task.
    fn work(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(connection) = &mut self.connection else {
            return false;
        };
        let runtime = &*self.endpoint.runtime;
        let (events, failure) = self.mailbox.poll(cx);
        let mut has_worked = !events.is_empty() || failure.is_some();
        for event in events {
            connection.handle_event(runtime.now(), event);
        }
        if let Some(error) = failure {
            connection.lose(error, None);
        }
        if let Some(now) = self.alarm.poll(runtime, connection.poll_timeout(), cx) {
            has_worked = true;
            connection.handle_timeout(now);
        }
        while let Some(event) = connection.poll_endpoint_event() {
            has_worked = true;
            if self.is_forgotten {
                continue;
            }
            self.is_forgotten = event.is_drained();
            if let Some(answer) = self.endpoint.handle_event(self.handle, event) {
                connection.handle_event(runtime.now(), answer);
            }
        }
        let room = self.endpoint.poll_room(cx);
        self.is_blocked = room == 0;
        let packets = std::iter::from_fn(|| connection.poll_packet());
        let packets: Vec<_> = packets.take(room).collect();
        if !packets.is_empty() {
            has_worked = true;
            self.last_packet = self.endpoint.send(packets);
        }
        has_worked
    }
}

impl Connection for QuinnConnection {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        loop {
            let has_worked = self.work(cx);
            let connection = self.connection();
            if connection.is_connected() {
                return Poll::Ready(Ok(Connected::new(
                    connection.version(),
                    TransportType::Quic,
                    connection.supports_datagrams(),
                )));
            }
            if let Some(error) = connection.error() {
                return Poll::Ready(Err(error.clone()));
            }
            if !has_worked {
                return Poll::Pending;
            }
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        loop {
            // First what is here: it may let us send more.
            if let Some(input) = self.connection.as_mut().and_then(|c| c.poll_input()) {
                return Poll::Ready(input);
            }
            if !self.work(cx) {
                return Poll::Pending;
            }
        }
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        if let Some(connection) = &mut self.connection {
            connection.handle_action(action);
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while self.work(cx) {}
        if self.is_blocked {
            return Poll::Pending;
        }
        self.endpoint.poll_sent(cx, self.last_packet)
    }

    fn error(&self) -> Option<TransportError> {
        self.connection().error().cloned()
    }
}

/// The transport goes on with it until the peer needs no answers any more.
impl Drop for QuinnConnection {
    fn drop(&mut self) {
        if let Some(mut connection) = self.connection.take()
            && !self.is_forgotten
        {
            connection.close(self.endpoint.runtime.now());
            self.endpoint.take_over(self.handle, connection);
        }
    }
}
