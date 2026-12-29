//! A server: a session for each connection, without I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use moqp::{Command, Error, Event, MoQSession, MoQSettings, Role, Setup, Timed, TrackData};

use crate::session_driver::{SessionConfig, SessionDriver};
use crate::transport::{AdapterEvent, Packet, SessionId, TransportAdapter};

/// Connections at the same time. More are refused.
const MAX_CONNECTIONS: usize = 1024;

/// Many sessions on one UDP socket. `A` is the transport, for example `QuinnAdapter`
/// for native QUIC.
///
/// It is a `sansio::Protocol` with the data and control planes of `MoQSession`, and
/// each message says which session it belongs to. Whoever runs it brings the
/// socket and the clock, for example `UdpDriver`.
///
/// A new session begins with its `Event::Setup` and ends with its
/// `Event::Closed`. All get the same `Setup` and `MoQSettings`.
#[derive(Debug)]
pub struct MoQServer<A: TransportAdapter> {
    now: Instant,
    adapter: A,
    config: SessionConfig,
    max_connections: usize,
    drivers: BTreeMap<SessionId, SessionDriver<A>>,

    /// Those that may have something for the network,
    has_packets: BTreeSet<SessionId>,
    /// and for the application.
    has_events: BTreeSet<SessionId>,
    has_data: BTreeSet<SessionId>,
    timers: BTreeSet<(Instant, SessionId)>,
    armed: HashMap<SessionId, Instant>,
}

impl<A: TransportAdapter> MoQServer<A> {
    pub fn new(
        now: Instant,
        adapter: A,
        setup: Setup,
        settings: MoQSettings,
    ) -> Result<Self, Error> {
        let config = SessionConfig {
            role: Role::Server,
            setup,
            settings,
        };
        config.check(now)?;
        Ok(Self {
            now,
            adapter,
            config,
            max_connections: MAX_CONNECTIONS,
            drivers: BTreeMap::new(),
            has_packets: BTreeSet::new(),
            has_events: BTreeSet::new(),
            has_data: BTreeSet::new(),
            timers: BTreeSet::new(),
            armed: HashMap::new(),
        })
    }

    /// 1024 at the start.
    pub fn set_max_connections(&mut self, max: usize) {
        self.max_connections = max;
    }

    /// Those whose handshake is through, and that have not ended.
    pub fn session_ids(&self) -> impl Iterator<Item = SessionId> {
        let connections = self.drivers.iter();
        let open = connections.filter(|(_, c)| c.session().is_some() && !c.is_closed);
        open.map(|(session_id, _)| *session_id)
    }

    pub fn session(&self, session_id: SessionId) -> Option<&MoQSession> {
        self.drivers.get(&session_id)?.session()
    }

    pub fn connection(&self, session_id: SessionId) -> Option<&A::Connection> {
        Some(self.drivers.get(&session_id)?.connection())
    }

    /// No connection is left, not even one that has ended.
    pub fn is_idle(&self) -> bool {
        self.drivers.is_empty()
    }

    fn accept(&mut self, incoming: A::Incoming) {
        if self.drivers.len() >= self.max_connections {
            log::warn!("too many connections: one is refused");
            return self.adapter.refuse(self.now, incoming);
        }
        if let Some((session_id, connection)) = self.adapter.accept(self.now, incoming) {
            let config = self.config.clone();
            let driver = SessionDriver::new(self.now, session_id, connection, config);
            self.drivers.insert(session_id, driver);
            // It has got its first packet already.
            let now = self.now;
            self.run(session_id, |driver, adapter| {
                driver.handle_timeout(adapter, now)
            });
        }
    }

    /// Does something with a connection. After that it may have output. An error is a
    /// bug, but one session must not end the others.
    fn run(
        &mut self,
        session_id: SessionId,
        action: impl FnOnce(&mut SessionDriver<A>, &mut A) -> Result<(), Error>,
    ) {
        if let Err(error) = self.try_run(session_id, action) {
            log::error!("the session {session_id:?} refused an input: {error}");
        }
    }

    fn try_run(
        &mut self,
        session_id: SessionId,
        action: impl FnOnce(&mut SessionDriver<A>, &mut A) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(driver) = self.drivers.get_mut(&session_id) else {
            return Err(Error::Closed);
        };
        let result = action(driver, &mut self.adapter);
        self.has_packets.insert(session_id);
        self.has_events.insert(session_id);
        self.has_data.insert(session_id);
        self.update(session_id);
        result
    }

    /// Sets the timer of a connection, or forgets the connection.
    fn update(&mut self, session_id: SessionId) {
        let Some(driver) = self.drivers.get_mut(&session_id) else {
            return;
        };
        let deadline = driver.poll_timeout();
        // Without a session, nobody has heard of it, and nobody waits for its end.
        let is_unknown = driver.session().is_none();
        let is_over = driver.is_drained() && (driver.is_closed || is_unknown);
        let old = match deadline {
            Some(deadline) if !is_over => self.armed.insert(session_id, deadline),
            _ => self.armed.remove(&session_id),
        };
        if let Some(old) = old {
            self.timers.remove(&(old, session_id));
        }
        if is_over {
            self.drivers.remove(&session_id);
            self.has_packets.remove(&session_id);
            self.has_events.remove(&session_id);
            self.has_data.remove(&session_id);
        } else if let Some(deadline) = deadline {
            self.timers.insert((deadline, session_id));
        }
    }
}

impl<A: TransportAdapter>
    sansio::Protocol<Timed<Packet>, Timed<(SessionId, TrackData)>, Timed<(SessionId, Command)>>
    for MoQServer<A>
{
    type Rout = Timed<(SessionId, TrackData)>;
    type Wout = Timed<Packet>;
    type Eout = Timed<(SessionId, Event)>;
    type Error = Error;
    type Time = Instant;

    /// From the network. Never an `Err`.
    fn handle_read(&mut self, packet: Timed<Packet>) -> Result<(), Error> {
        self.now = self.now.max(packet.now);
        match self.adapter.handle_read(packet) {
            // A late one, for a connection that is forgotten.
            Some(AdapterEvent::Input(session_id, _)) if !self.drivers.contains_key(&session_id) => {
            }
            Some(AdapterEvent::Input(session_id, input)) => {
                let input = Timed::new(self.now, input);
                self.run(session_id, |driver, adapter| {
                    driver.handle_packet(adapter, input)
                });
            }
            Some(AdapterEvent::Incoming(incoming)) => self.accept(incoming),
            None => {}
        }
        Ok(())
    }

    /// Data plane, to the application.
    fn poll_read(&mut self) -> Option<Self::Rout> {
        while let Some(&session_id) = self.has_data.first() {
            let driver = self.drivers.get_mut(&session_id);
            if let Some(data) = driver.and_then(|c| c.poll_read()) {
                // There may be room for more now, or the end may be next.
                self.has_packets.insert(session_id);
                self.has_events.insert(session_id);
                return Some(Timed::new(data.now, (session_id, data.message)));
            }
            self.has_data.remove(&session_id);
        }
        None
    }

    /// Data plane, from the application.
    fn handle_write(&mut self, data: Timed<(SessionId, TrackData)>) -> Result<(), Error> {
        self.now = self.now.max(data.now);
        let (session_id, message) = data.message;
        let data = Timed::new(data.now, message);
        self.try_run(session_id, |driver, adapter| {
            driver.handle_write(adapter, data)
        })
    }

    /// To the network.
    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        if let Some(packet) = self.adapter.poll_write() {
            return Some(packet);
        }
        while let Some(&session_id) = self.has_packets.first() {
            if let Some(driver) = self.drivers.get_mut(&session_id) {
                match driver.poll_packet(&mut self.adapter) {
                    Ok(Some(packet)) => return Some(packet),
                    Ok(None) => {}
                    Err(error) => {
                        log::error!("the session {session_id:?} refused an input: {error}");
                    }
                }
                self.has_events.insert(session_id);
                self.has_data.insert(session_id);
            }
            self.has_packets.remove(&session_id);
            self.update(session_id);
        }
        None
    }

    /// Control plane, from the application.
    fn handle_event(&mut self, command: Timed<(SessionId, Command)>) -> Result<(), Error> {
        self.now = self.now.max(command.now);
        let (session_id, message) = command.message;
        let command = Timed::new(command.now, message);
        self.try_run(session_id, |driver, adapter| {
            driver.handle_event(adapter, command)
        })
    }

    /// Control plane, to the application.
    fn poll_event(&mut self) -> Option<Self::Eout> {
        while let Some(&session_id) = self.has_events.first() {
            let driver = self.drivers.get_mut(&session_id);
            let is_known = driver.as_ref().is_some_and(|c| c.session().is_some());
            let event = driver.and_then(|driver| driver.poll_event());
            // A handshake that fails is not the business of the application.
            if let Some(event) = event
                && is_known
            {
                self.update(session_id);
                return Some(Timed::new(event.now, (session_id, event.message)));
            }
            self.has_events.remove(&session_id);
        }
        None
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        let now = self.now;
        let expired = self.timers.iter().take_while(|(at, _)| *at <= now);
        let expired: Vec<_> = expired.map(|(_, session_id)| *session_id).collect();
        for session_id in expired {
            self.run(session_id, |driver, adapter| {
                driver.handle_timeout(adapter, now)
            });
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.timers.first().map(|(at, _)| *at)
    }

    /// Closes all sessions. Then send what `poll_write` still has.
    fn close(&mut self, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        let now = self.now;
        let session_ids: Vec<_> = self.drivers.keys().copied().collect();
        for session_id in session_ids {
            self.run(session_id, |driver, adapter| driver.close(adapter, now));
        }
        self.adapter.close(); // No new ones.
        Ok(())
    }
}
