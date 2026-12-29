//! A client: one session on one connection, without I/O.

use std::net::SocketAddr;
use std::time::Instant;

use moqp::{Command, Error, Event, MoQSession, MoQSettings, Role, Setup, Timed, TrackData};

use crate::session_driver::{SessionConfig, SessionDriver};
use crate::transport::{AdapterEvent, Packet, TransportAdapter};

/// Why a client cannot even begin.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MoQClientError<A> {
    /// The setup or the settings are wrong.
    #[error("no session: {0}")]
    Session(Error),
    /// The transport does not know how.
    #[error("cannot connect: {0}")]
    Connect(A),
}

/// A session of a client, with its connection. `A` is the transport, for example
/// `QuinnAdapter` for native QUIC.
///
/// It is a `sansio::Protocol` with the same data and control planes as
/// `MoQSession`. Only its lower side is another one: UDP datagrams. Whoever runs it
/// brings the socket and the clock, for example `UdpDriver`.
///
/// The first event is `Event::Setup`; there is nothing to do before. If the
/// connection fails, `Event::Closed` is the only event, and `connection` knows why.
#[derive(Debug)]
pub struct MoQClient<A: TransportAdapter> {
    now: Instant,
    adapter: A,
    driver: SessionDriver<A>,
}

impl<A: TransportAdapter> MoQClient<A> {
    /// Begins to connect. `server_name` is what the certificate must be for.
    pub fn new(
        now: Instant,
        mut adapter: A,
        remote: SocketAddr,
        server_name: &str,
        setup: Setup,
        settings: MoQSettings,
    ) -> Result<Self, MoQClientError<A::ConnectError>> {
        let config = SessionConfig {
            role: Role::Client,
            setup,
            settings,
        };
        config.check(now).map_err(MoQClientError::Session)?;
        let connection = adapter.connect(now, remote, server_name);
        let (session_id, connection) = connection.map_err(MoQClientError::Connect)?;
        Ok(Self {
            now,
            adapter,
            driver: SessionDriver::new(now, session_id, connection, config),
        })
    }

    /// `None`: there is no connection yet.
    pub fn session(&self) -> Option<&MoQSession> {
        self.driver.session()
    }

    pub fn connection(&self) -> &A::Connection {
        self.driver.connection()
    }

    /// `Event::Closed` is out, and the peer has been told. The program can end.
    pub fn is_closed(&self) -> bool {
        self.driver.is_closed
    }
}

impl<A: TransportAdapter> sansio::Protocol<Timed<Packet>, Timed<TrackData>, Timed<Command>>
    for MoQClient<A>
{
    type Rout = Timed<TrackData>;
    type Wout = Timed<Packet>;
    type Eout = Timed<Event>;
    type Error = Error;
    type Time = Instant;

    /// From the network. Never an `Err`.
    fn handle_read(&mut self, packet: Timed<Packet>) -> Result<(), Error> {
        self.now = self.now.max(packet.now);
        match self.adapter.handle_read(packet) {
            Some(AdapterEvent::Input(_, input)) => {
                let input = Timed::new(self.now, input);
                self.driver.handle_packet(&mut self.adapter, input)
            }
            // This is no server.
            Some(AdapterEvent::Incoming(incoming)) => {
                self.adapter.refuse(self.now, incoming);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Data plane, to the application.
    fn poll_read(&mut self) -> Option<Timed<TrackData>> {
        self.driver.poll_read()
    }

    /// Data plane, from the application.
    fn handle_write(&mut self, data: Timed<TrackData>) -> Result<(), Error> {
        self.driver.handle_write(&mut self.adapter, data)
    }

    /// To the network.
    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        if let Some(packet) = self.adapter.poll_write() {
            return Some(packet);
        }
        let packet = self.driver.poll_packet(&mut self.adapter);
        packet.unwrap_or_else(|error| {
            log::error!("the session refused an input: {error}");
            None
        })
    }

    /// Control plane, from the application.
    fn handle_event(&mut self, command: Timed<Command>) -> Result<(), Error> {
        self.driver.handle_event(&mut self.adapter, command)
    }

    /// Control plane, to the application.
    fn poll_event(&mut self) -> Option<Timed<Event>> {
        self.driver.poll_event()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        self.driver.handle_timeout(&mut self.adapter, self.now)
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.driver.poll_timeout()
    }

    /// May be called again. Then send what `poll_write` still has.
    fn close(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        self.driver.close(&mut self.adapter, self.now)
    }
}
