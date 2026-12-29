//! All connections of one socket, and the task that moves their packets.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::poll_fn;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use bytes::BytesMut;
use quinn_proto::{
    ClientConfig, ConnectError, ConnectionEvent, ConnectionHandle, DatagramEvent, Endpoint,
    EndpointEvent, Incoming, ServerConfig, Transmit,
};

use super::connection::QuinnConnection;
use super::sans_io::{SansIoConnection, to_packet};
use crate::runtime::{Alarm, AsyncUdpSocket, EcnCodepoint, Packet, Runtime};
use crate::sync::{Shared, Wakes, register};
use crate::transport::{Connection, Transport};
use crate::{MoQUri, TransportError};

#[cfg(test)]
mod tests;

/// Of clients that connect to us.
const MAX_CONNECTIONS: usize = 1024;

/// Packets that wait for one connection. What comes when it is full is lost.
const MAX_RECEIVED: usize = 512;

/// Packets of all connections that wait for the socket. When it is full, the
/// connections make no new ones.
const MAX_TO_SEND: usize = 1024;

/// So many go to the socket at a time.
const BATCH: usize = 64;

/// After so many rounds without a pause, other tasks get their turn.
const ROUNDS: usize = 8;

/// QUIC on one UDP socket. A client and a server can share it, and any number of
/// connections.
///
/// A task in the background moves the packets. It goes on after the transport is dropped,
/// until the last connection has ended.
#[derive(Debug)]
pub struct QuinnTransport {
    shared: Arc<EndpointRef>,
}

impl QuinnTransport {
    /// For clients, on this address. Port 0 is any free one. `config` comes from
    /// `client_config`.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ClientConfig,
    ) -> io::Result<Self> {
        let endpoint = Endpoint::new(Arc::default(), None, false, None);
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        Self::new(runtime, socket, endpoint, Some(config))
    }

    /// For a server, on this address. `config` comes from `server_config`.
    pub fn server(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ServerConfig,
    ) -> io::Result<Self> {
        let endpoint = Endpoint::new(Arc::default(), Some(Arc::new(config)), false, None);
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        Self::new(runtime, socket, endpoint, None)
    }

    /// With a socket that is there already, and an endpoint that is configured in another
    /// way: for example so that it does the same on every run, or so that it looks for the
    /// path MTU. That needs a socket that does not let packets be fragmented.
    ///
    /// With `client`, it can connect. With a server configuration in `endpoint`, it can
    /// accept.
    pub fn new(
        runtime: Arc<dyn Runtime>,
        socket: Box<dyn AsyncUdpSocket>,
        endpoint: Endpoint,
        client: Option<ClientConfig>,
    ) -> io::Result<Self> {
        let shared = Arc::new(EndpointRef {
            local_addr: socket.local_addr()?,
            state: Shared::new(EndpointState {
                now: runtime.now(),
                endpoint,
                client,
                connections: BTreeMap::new(),
                deadlines: BTreeSet::new(),
                incoming: VecDeque::new(),
                from_clients: 0,
                max_connections: MAX_CONNECTIONS,
                is_closed: false,
                is_dropped: false,
                failure: None,
                to_send: VecDeque::new(),
                queued: 0,
                sent: 0,
                task: None,
                acceptors: Vec::new(),
                senders: Vec::new(),
                wakers: Vec::new(),
            }),
            runtime: runtime.clone(),
        });
        runtime.spawn(Box::pin(EndpointDriver {
            shared: shared.clone(),
            socket,
            alarm: Alarm::default(),
            outgoing: VecDeque::new(),
            incoming: Vec::new(),
        }));
        Ok(Self { shared })
    }

    /// From now on it can connect, too.
    pub fn set_client_config(&self, config: ClientConfig) {
        self.shared.state.with(|state| state.client = Some(config));
    }

    /// How many clients may be connected. More are refused before their handshake. Those
    /// that nobody has accepted yet count too. The default is 1024.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.shared
            .state
            .with(|state| state.max_connections = max_connections);
    }

    /// The same as `Transport::connect`, for a layer on top of QUIC. `server_name` is
    /// what the certificate must be for.
    pub fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<QuinnConnection, TransportError> {
        let remote = match (self.shared.local_addr, remote) {
            // A socket for IPv6 may also reach IPv4, but only in this form.
            (SocketAddr::V6(_), SocketAddr::V4(v4)) => (v4.ip().to_ipv6_mapped(), v4.port()).into(),
            (SocketAddr::V4(_), SocketAddr::V6(_)) => {
                return Err(TransportError::new("the socket is only for IPv4"));
            }
            _ => remote,
        };
        let now = self.shared.runtime.now();
        let parts = self
            .shared
            .state
            .with(|state| state.connect(now, remote, server_name))?;
        Ok(QuinnConnection::new(self.shared.clone(), parts))
    }

    /// The same as `Transport::poll_accept`, for a layer on top of QUIC.
    pub fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuinnConnection>> {
        let now = self.shared.runtime.now();
        let parts = self.shared.state.with(|state| {
            let parts = state.accept(now);
            if parts.is_none() && !state.is_closed && state.failure.is_none() {
                register(&mut state.acceptors, cx.waker());
                return Poll::Pending;
            }
            Poll::Ready(parts)
        });
        parts.map(|parts| Some(QuinnConnection::new(self.shared.clone(), parts?)))
    }

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }
}

impl Transport for QuinnTransport {
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError> {
        Ok(Box::new(self.open(remote, uri.host())?))
    }

    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>> {
        let connection = self.poll_incoming(cx);
        connection.map(|connection| Some(Box::new(connection?) as _))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.shared.local_addr)
    }

    fn close(&self) {
        self.shared.state.with(EndpointState::close);
    }
}

impl Drop for QuinnTransport {
    fn drop(&mut self) {
        self.shared.state.with(|state| {
            state.close();
            state.is_dropped = true;
            state.wake_task();
        });
    }
}

/// Shared by the transport, its task and its connections.
#[derive(Debug)]
pub(super) struct EndpointRef {
    pub(super) runtime: Arc<dyn Runtime>,
    local_addr: SocketAddr,
    /// Never locked during a system call.
    state: Shared<EndpointState>,
}

#[derive(Debug)]
struct EndpointState {
    now: Instant,
    endpoint: Endpoint,
    client: Option<ClientConfig>,
    /// By `ConnectionHandle`. `quinn_proto` uses its number again when a connection has
    /// gone, and so has its entry here.
    connections: BTreeMap<usize, Entry>,
    /// Of the connections that nobody has any more.
    deadlines: BTreeSet<(Instant, usize)>,
    /// Nobody has accepted them yet.
    incoming: VecDeque<Incoming>,
    /// Those in `connections` that count.
    from_clients: usize,
    max_connections: usize,
    is_closed: bool,
    is_dropped: bool,
    /// The task has ended too early, so nothing moves any more.
    failure: Option<TransportError>,

    to_send: VecDeque<Packet>,
    /// All packets that were ever in `to_send`,
    queued: u64,
    /// and those that the socket has got.
    sent: u64,

    /// Set when the task sleeps.
    task: Option<Waker>,
    acceptors: Vec<Waker>,
    /// They wait until packets have left.
    senders: Vec<Waker>,
    /// Woken as soon as the state is free.
    wakers: Vec<Waker>,
}

#[derive(Debug)]
struct Entry {
    is_from_client: bool,
    owner: Owner,
}

#[derive(Debug)]
enum Owner {
    /// A `QuinnConnection`.
    Session(Arc<Mailbox>),
    /// The task: the connection is closed, and only answers late packets. With its place
    /// in `deadlines`.
    Task(Box<SansIoConnection>, Option<Instant>),
}

/// What a `QuinnConnection` begins with.
pub(super) struct Parts {
    pub(super) handle: ConnectionHandle,
    pub(super) mailbox: Arc<Mailbox>,
    pub(super) connection: SansIoConnection,
}

/// From the task to one connection.
#[derive(Debug, Default)]
pub(super) struct Mailbox(Mutex<Mail>);

#[derive(Debug, Default)]
struct Mail {
    events: VecDeque<ConnectionEvent>,
    failure: Option<TransportError>,
    waker: Option<Waker>,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, Mail> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns who waits for it.
    fn push(&self, event: ConnectionEvent) -> Option<Waker> {
        let mut mail = self.lock();
        if mail.events.len() >= MAX_RECEIVED {
            log::debug!("a packet is lost: its connection is too slow");
            return None;
        }
        mail.events.push_back(event);
        mail.waker.take()
    }

    fn fail(&self, error: &TransportError) -> Option<Waker> {
        let mut mail = self.lock();
        mail.failure = Some(error.clone());
        mail.waker.take()
    }

    /// If there is nothing, it wakes the task when something comes.
    pub(super) fn poll(
        &self,
        cx: &mut Context<'_>,
    ) -> (VecDeque<ConnectionEvent>, Option<TransportError>) {
        let mut mail = self.lock();
        if mail.events.is_empty() && mail.failure.is_none() {
            mail.waker = Some(cx.waker().clone());
        }
        (std::mem::take(&mut mail.events), mail.failure.take())
    }
}

impl Wakes for EndpointState {
    fn take_wakers(&mut self) -> Vec<Waker> {
        std::mem::take(&mut self.wakers)
    }
}

impl EndpointState {
    fn wake_task(&mut self) {
        self.wakers.extend(self.task.take());
    }

    // --- Connections begin

    fn add(
        &mut self,
        handle: ConnectionHandle,
        connection: quinn_proto::Connection,
        is_from_client: bool,
    ) -> Parts {
        let mailbox = Arc::new(Mailbox::default());
        let entry = Entry {
            is_from_client,
            owner: Owner::Session(mailbox.clone()),
        };
        self.connections.insert(handle.0, entry);
        self.from_clients += usize::from(is_from_client);
        Parts {
            handle,
            mailbox,
            connection: SansIoConnection::new(self.now, connection),
        }
    }

    fn connect(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<Parts, TransportError> {
        self.now = self.now.max(now);
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let config = self.client.clone();
        let config = config.ok_or(ConnectError::NoDefaultClientConfig);
        let connection = config
            .and_then(|config| self.endpoint.connect(self.now, config, remote, server_name))
            .map_err(TransportError::new)?;
        Ok(self.add(connection.0, connection.1, false))
    }

    fn on_incoming(&mut self, incoming: Incoming) {
        if self.is_closed || self.from_clients + self.incoming.len() >= self.max_connections {
            log::debug!("a connection is refused");
            return self.refuse(incoming);
        }
        self.incoming.push_back(incoming);
        self.wakers.append(&mut self.acceptors);
    }

    fn refuse(&mut self, incoming: Incoming) {
        let mut answer = Vec::new();
        let transmit = self.endpoint.refuse(incoming, &mut answer);
        self.answer(&transmit, answer);
    }

    fn accept(&mut self, now: Instant) -> Option<Parts> {
        self.now = self.now.max(now);
        while let Some(incoming) = self.incoming.pop_front() {
            let mut answer = Vec::new();
            match self.endpoint.accept(incoming, self.now, &mut answer, None) {
                Ok((handle, connection)) => return Some(self.add(handle, connection, true)),
                Err(error) => {
                    log::debug!("a connection could not be accepted: {}", error.cause);
                    if let Some(transmit) = error.response {
                        self.answer(&transmit, answer);
                    }
                }
            }
        }
        None
    }

    fn close(&mut self) {
        self.is_closed = true;
        self.endpoint.set_server_config(None);
        for incoming in std::mem::take(&mut self.incoming) {
            self.refuse(incoming);
        }
        self.wakers.append(&mut self.acceptors);
    }

    // --- Packets

    /// The answer to a packet that belongs to no connection.
    fn answer(&mut self, transmit: &Transmit, contents: Vec<u8>) {
        if self.to_send.len() < MAX_TO_SEND {
            self.send([to_packet(transmit, contents)]);
        }
    }

    fn send(&mut self, packets: impl IntoIterator<Item = Packet>) {
        let before = self.to_send.len();
        self.to_send.extend(packets);
        self.queued += (self.to_send.len() - before) as u64;
        self.wake_task();
    }

    fn receive(&mut self, now: Instant, packet: Packet) {
        self.now = self.now.max(now);
        let ecn = packet.ecn.map(|ecn| match ecn {
            EcnCodepoint::Ect0 => quinn_proto::EcnCodepoint::Ect0,
            EcnCodepoint::Ect1 => quinn_proto::EcnCodepoint::Ect1,
            EcnCodepoint::Ce => quinn_proto::EcnCodepoint::Ce,
        });
        let data = BytesMut::from(&packet.contents[..]);
        let mut answer = Vec::new();
        let (remote, local_ip) = (packet.remote, packet.local_ip);
        let event = self
            .endpoint
            .handle(self.now, remote, local_ip, ecn, data, &mut answer);
        match event {
            None => {}
            Some(DatagramEvent::ConnectionEvent(handle, event)) => {
                self.pass_on(handle, event);
            }
            Some(DatagramEvent::NewConnection(incoming)) => self.on_incoming(incoming),
            Some(DatagramEvent::Response(transmit)) => self.answer(&transmit, answer),
        }
    }

    fn pass_on(&mut self, handle: ConnectionHandle, event: ConnectionEvent) {
        match self.connections.get_mut(&handle.0) {
            Some(Entry {
                owner: Owner::Session(mailbox),
                ..
            }) => self.wakers.extend(mailbox.push(event)),
            Some(Entry {
                owner: Owner::Task(connection, _),
                ..
            }) => {
                connection.handle_event(self.now, event);
                self.run(handle);
            }
            None => {}
        }
    }

    /// From a connection. The answer is for the same one.
    fn handle_event(
        &mut self,
        handle: ConnectionHandle,
        event: EndpointEvent,
    ) -> Option<ConnectionEvent> {
        if event.is_drained() {
            self.forget(handle); // The next connection may get this number.
        }
        self.endpoint.handle_event(handle, event)
    }

    // --- Connections end

    fn forget(&mut self, handle: ConnectionHandle) {
        if let Some(entry) = self.connections.remove(&handle.0) {
            self.from_clients -= usize::from(entry.is_from_client);
            if let Owner::Task(_, Some(deadline)) = entry.owner {
                self.deadlines.remove(&(deadline, handle.0));
            }
        }
        if self.is_dropped {
            self.wake_task(); // It may have been the last one.
        }
    }

    /// Its session does not need it any more, but the peer may.
    fn take_over(&mut self, handle: ConnectionHandle, connection: Box<SansIoConnection>) {
        if self.failure.is_some() {
            return self.forget(handle);
        }
        if let Some(entry) = self.connections.get_mut(&handle.0) {
            entry.owner = Owner::Task(connection, None);
            self.run(handle);
            self.wake_task();
        }
    }

    /// One of the connections that only answer. Call it after everything that happens to
    /// it.
    fn run(&mut self, handle: ConnectionHandle) {
        // Those that are lost here come again if the peer needs them.
        let mut packets = Vec::new();
        while let Some(Entry {
            owner: Owner::Task(connection, deadline),
            ..
        }) = self.connections.get_mut(&handle.0)
        {
            packets.extend(std::iter::from_fn(|| connection.poll_packet()));
            let Some(event) = connection.poll_endpoint_event() else {
                let next = connection.poll_timeout();
                let last = std::mem::replace(deadline, next);
                if last != next {
                    if let Some(last) = last {
                        self.deadlines.remove(&(last, handle.0));
                    }
                    self.deadlines.extend(next.map(|next| (next, handle.0)));
                }
                break;
            };
            if let Some(answer) = self.handle_event(handle, event) {
                self.pass_on(handle, answer);
            }
        }
        packets.truncate(MAX_TO_SEND.saturating_sub(self.to_send.len()));
        if !packets.is_empty() {
            self.send(packets);
        }
    }

    fn handle_timeout(&mut self, now: Instant) {
        self.now = self.now.max(now);
        let due = self.deadlines.iter();
        let due: Vec<_> = due
            .take_while(|(deadline, _)| *deadline <= self.now)
            .map(|(_, handle)| *handle)
            .collect();
        for handle in due {
            if let Some(Entry {
                owner: Owner::Task(connection, _),
                ..
            }) = self.connections.get_mut(&handle)
            {
                connection.handle_timeout(self.now);
            }
            self.run(ConnectionHandle(handle));
        }
    }

    /// The task has ended. Nobody may wait for it now.
    fn fail(&mut self, error: TransportError) {
        if self.failure.is_some() {
            return;
        }
        self.is_closed = true;
        for incoming in std::mem::take(&mut self.incoming) {
            self.endpoint.ignore(incoming);
        }
        self.deadlines.clear();
        self.connections.retain(|_, entry| match &entry.owner {
            Owner::Session(mailbox) => {
                self.wakers.extend(mailbox.fail(&error));
                true
            }
            Owner::Task(..) => false,
        });
        self.to_send.clear();
        self.wakers.append(&mut self.acceptors);
        self.wakers.append(&mut self.senders);
        self.failure = Some(error);
    }
}

/// For the connections.
impl EndpointRef {
    pub(super) fn handle_event(
        &self,
        handle: ConnectionHandle,
        event: EndpointEvent,
    ) -> Option<ConnectionEvent> {
        self.state.with(|state| state.handle_event(handle, event))
    }

    /// How many packets the task takes now. If there is no room, it wakes the task of the
    /// connection when there is.
    pub(super) fn poll_room(&self, cx: &mut Context<'_>) -> usize {
        self.state.with(|state| {
            if state.failure.is_some() {
                return BATCH; // `send` drops them.
            }
            let room = MAX_TO_SEND.saturating_sub(state.to_send.len());
            if room == 0 {
                register(&mut state.senders, cx.waker());
            }
            room.min(BATCH)
        })
    }

    /// Returns a number for `poll_sent`.
    pub(super) fn send(&self, packets: Vec<Packet>) -> u64 {
        self.state.with(|state| {
            if state.failure.is_none() {
                state.send(packets);
            }
            state.queued
        })
    }

    /// Ready when the socket has got everything up to there.
    pub(super) fn poll_sent(&self, cx: &mut Context<'_>, queued: u64) -> Poll<()> {
        self.state.with(|state| {
            if state.sent >= queued || state.failure.is_some() {
                return Poll::Ready(());
            }
            register(&mut state.senders, cx.waker());
            Poll::Pending
        })
    }

    pub(super) fn take_over(&self, handle: ConnectionHandle, connection: SansIoConnection) {
        let connection = Box::new(connection);
        self.state.with(|state| state.take_over(handle, connection));
    }
}

/// The task.
struct EndpointDriver {
    shared: Arc<EndpointRef>,
    socket: Box<dyn AsyncUdpSocket>,
    alarm: Alarm,
    /// The socket did not take them yet.
    outgoing: VecDeque<Packet>,
    incoming: Vec<Packet>,
}

enum Round {
    GoesOn,
    /// Something will wake the task.
    Waits,
    Over,
}

impl Future for EndpointDriver {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        for _ in 0..ROUNDS {
            match self.round(cx) {
                Ok(Round::GoesOn) => {}
                Ok(Round::Waits) => return Poll::Pending,
                Ok(Round::Over) => return Poll::Ready(()),
                Err(error) => {
                    log::error!("the socket has failed: {error}");
                    self.end(TransportError::new(error));
                    return Poll::Ready(());
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Also if the runtime has thrown the task away.
impl Drop for EndpointDriver {
    fn drop(&mut self) {
        self.end(TransportError::new("the task of the transport has ended"));
    }
}

impl EndpointDriver {
    fn end(&self, error: TransportError) {
        self.shared.state.with(|state| state.fail(error));
    }

    /// Everything has its turn in each round, so nothing can keep the others waiting.
    fn round(&mut self, cx: &mut Context<'_>) -> io::Result<Round> {
        self.shared.state.with(|state| {
            let count = state.to_send.len().min(BATCH - self.outgoing.len());
            self.outgoing.extend(state.to_send.drain(..count));
        });
        let is_blocked = self.send(cx);
        let has_received = self.receive(cx)?;

        let now = self.shared.runtime.now();
        Ok(self.shared.state.with(|state| {
            for packet in self.incoming.drain(..) {
                state.receive(now, packet);
            }
            let deadline = state.deadlines.first().map(|(deadline, _)| *deadline);
            let due = self.alarm.poll(&*self.shared.runtime, deadline, cx);
            if let Some(now) = due {
                state.handle_timeout(now);
            }
            let has_more = !state.to_send.is_empty() && !is_blocked;
            if has_received || due.is_some() || has_more {
                return Round::GoesOn;
            }
            let is_idle = state.connections.is_empty() && self.outgoing.is_empty();
            if state.is_dropped && is_idle && state.to_send.is_empty() {
                return Round::Over;
            }
            state.task = Some(cx.waker().clone());
            Round::Waits
        }))
    }

    /// `true`: the socket wakes the task when it takes more.
    fn send(&mut self, cx: &mut Context<'_>) -> bool {
        let before = self.outgoing.len();
        let mut is_blocked = false;
        while let Some(packet) = self.outgoing.front() {
            match self.socket.poll_send(cx, packet) {
                Poll::Pending => {
                    is_blocked = true;
                    break;
                }
                Poll::Ready(Ok(())) => {}
                // It is as if the network had lost it. The peer may be gone, or the
                // buffers are full.
                Poll::Ready(Err(error)) => log::debug!("a packet was not sent: {error}"),
            }
            self.outgoing.pop_front();
        }
        let sent = before - self.outgoing.len();
        if sent > 0 {
            self.shared.state.with(|state| {
                state.sent += sent as u64;
                state.wakers.append(&mut state.senders);
            });
        }
        is_blocked
    }

    /// `false`: the socket wakes the task when there is something.
    fn receive(&mut self, cx: &mut Context<'_>) -> io::Result<bool> {
        match self.socket.poll_recv(cx, &mut self.incoming) {
            Poll::Pending => Ok(false),
            Poll::Ready(Ok(())) => Ok(true),
            Poll::Ready(Err(error)) => match error.kind() {
                // Somebody has no socket there. Anybody can say that, so QUIC has to
                // find out itself.
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::Interrupted => Ok(true),
                _ => Err(error),
            },
        }
    }
}
