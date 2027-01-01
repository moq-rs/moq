//! The socket of `quiche`, and the connections on it.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use boring::ssl::{SslRef, SslVerifyMode};
use bytes::BytesMut;
use quiche::{Config, ConnectionId, Header, RecvInfo, Type};

use super::carrier::{Carrier, Farewell};
use super::config::{MAX_PACKET, MIN_PACKET};
use super::connection::QuicheConnection;
use crate::transport::quic::QuicTransport;
use crate::transport::{Connection, Transport};
use crate::udp::{BATCH_SIZE, RecvMeta, Transmit};
use crate::{AsyncUdpSocket, MoQUri, Runtime, TransportError};

/// Of clients that connect to us.
const MAX_CONNECTIONS: usize = 1024;

/// Packets that wait for one connection. What comes when it is full is lost.
const MAX_RECEIVED: usize = 4096;

/// The same before the application has accepted the connection. A client has little to say
/// before the handshake.
const MAX_RECEIVED_EARLY: usize = 16;

/// After so many rounds without a pause, other tasks get their turn.
const ROUNDS: usize = 8;

/// Of the IDs that we choose for our connections.
const ID_LENGTH: usize = 8;

/// RFC 9000, 7.2: a client has to choose an ID that is at least so long.
const MIN_CLIENT_ID_LENGTH: usize = 8;

/// CONNECTION_REFUSED of RFC 9000, 20.1.
const REFUSED: u64 = 2;

/// QUIC on one UDP socket, for any number of connections. A client and a server can share it.
///
/// A task in the background takes the packets that arrive. It goes on after the transport is
/// dropped, until the last connection has ended.
#[derive(Debug)]
pub struct QuicheTransport {
    endpoint: Arc<EndpointRef>,
}

impl QuicheTransport {
    /// Creates a transport for clients on this local address. Port 0 is any free port.
    ///
    /// `config` comes from [`client_config`](super::client_config).
    ///
    /// # Errors
    ///
    /// Fails if the socket cannot be bound.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: Config,
    ) -> io::Result<Self> {
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        Self::new(runtime, socket, Some(config), None)
    }

    /// Creates a transport for a server on this local address.
    ///
    /// `config` comes from [`server_config`](super::server_config), and has a certificate. With
    /// [`set_client_config`](Self::set_client_config), the transport can also connect.
    ///
    /// # Errors
    ///
    /// Fails if the socket cannot be bound.
    pub fn server(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: Config,
    ) -> io::Result<Self> {
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        Self::new(runtime, socket, None, Some(config))
    }

    /// Creates a transport on a socket that is bound already. With a configuration in `client`, it
    /// can connect. With one in `server`, it can accept.
    pub fn new(
        runtime: Arc<dyn Runtime>,
        socket: Arc<dyn AsyncUdpSocket>,
        client: Option<Config>,
        server: Option<Config>,
    ) -> io::Result<Self> {
        let endpoint = Arc::new(EndpointRef {
            local_addr: socket.local_addr()?,
            state: Mutex::new(State {
                client: client.map(|config| fit(config, &*socket)),
                server: server.map(|config| fit(config, &*socket)),
                routes: HashMap::new(),
                incoming: VecDeque::new(),
                clients: 0,
                max_connections: MAX_CONNECTIONS,
                is_closed: false,
                is_dropped: false,
                failure: None,
                farewells: Vec::new(),
                task: None,
                acceptors: Vec::new(),
            }),
            socket: socket.clone(),
            runtime: runtime.clone(),
        });
        let size = MAX_PACKET * socket.max_receive_segments().max(1);
        runtime.spawn(Box::pin(EndpointDriver {
            endpoint: endpoint.clone(),
            buffer: vec![0; size * BATCH_SIZE].into(),
        }));
        Ok(Self { endpoint })
    }

    /// Sets the configuration for new connections to servers. From now on, the transport can
    /// connect.
    pub fn set_client_config(&self, config: Config) {
        let config = fit(config, &*self.endpoint.socket);
        self.endpoint.lock().client = Some(config);
    }

    /// Sets how many clients may be connected at the same time. The default is 1024.
    ///
    /// More of them are refused before their handshake. Those that nobody has accepted yet count
    /// too.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.endpoint.lock().max_connections = max_connections;
    }

    /// Begins to connect, for a layer on top of QUIC. An application uses [`Transport::connect`].
    ///
    /// The certificate must be for `server_name`, which is a name or an IP address.
    pub fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<QuicheConnection, TransportError> {
        let remote = match (self.endpoint.local_addr, remote) {
            // A socket for IPv6 may also reach IPv4, but only in this form.
            (SocketAddr::V6(_), SocketAddr::V4(v4)) => (v4.ip().to_ipv6_mapped(), v4.port()).into(),
            (SocketAddr::V4(_), SocketAddr::V6(_)) => {
                return Err(TransportError::new("the socket is only for IPv4"));
            }
            _ => remote,
        };
        let carrier = self.endpoint.connect(remote, server_name)?;
        Ok(QuicheConnection::new(self.endpoint.clone(), carrier, None))
    }

    /// Returns the next connection that a client has opened, for a layer on top of QUIC. An
    /// application uses [`accept`](Self::accept).
    pub fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuicheConnection>> {
        let accepted = self.endpoint.poll_accept(cx);
        accepted.map(|accepted| {
            let (carrier, guest) = accepted?;
            let endpoint = self.endpoint.clone();
            Some(QuicheConnection::new(endpoint, carrier, Some(guest)))
        })
    }

    /// Waits for the next connection of a client. It has not begun its handshake yet:
    /// [`MoQTSession::accept`](crate::MoQTSession::accept) does that. Returns `None` when there will
    /// be no more.
    ///
    /// If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }
}

impl Transport for QuicheTransport {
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
        Ok(self.endpoint.local_addr)
    }

    fn close(&self) {
        self.endpoint.close();
    }
}

impl QuicTransport for QuicheTransport {
    type Connection = QuicheConnection;

    fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<QuicheConnection, TransportError> {
        self.open(remote, server_name)
    }

    fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuicheConnection>> {
        self.poll_incoming(cx)
    }

    fn set_max_connections(&self, max_connections: usize) {
        self.set_max_connections(max_connections);
    }
}

impl Drop for QuicheTransport {
    fn drop(&mut self) {
        self.endpoint.close();
        let mut state = self.endpoint.lock();
        state.is_dropped = true;
        state.wake_task();
    }
}

/// Larger packets than every path can carry only work if the network says when they are too
/// large.
fn fit(mut config: Config, socket: &dyn AsyncUdpSocket) -> Config {
    if socket.may_fragment() {
        config.discover_pmtu(false);
        config.set_max_send_udp_payload_size(MIN_PACKET);
    }
    config
}

/// Shared by the transport, its task and its connections.
#[derive(Debug)]
pub(super) struct EndpointRef {
    pub(super) runtime: Arc<dyn Runtime>,
    socket: Arc<dyn AsyncUdpSocket>,
    local_addr: SocketAddr,
    /// Never drop a `Route`, a `Carrier` or a `Guest` while it is locked: they lock it, too.
    state: Mutex<State>,
}

struct State {
    client: Option<Config>,
    server: Option<Config>,
    /// By the ID that the packets of the peer have.
    routes: HashMap<ConnectionId<'static>, Arc<Inbox>>,
    /// Nobody has accepted them yet.
    incoming: VecDeque<Incoming>,
    /// Connections of clients, with those in `incoming`.
    clients: usize,
    max_connections: usize,
    is_closed: bool,
    is_dropped: bool,
    /// The task has ended too early, so no packets come any more.
    failure: Option<TransportError>,
    /// Connections that nobody has any more. The task makes a task for each: only there is
    /// it sure that the runtime takes one.
    farewells: Vec<Farewell>,
    task: Option<Waker>,
    acceptors: Vec<Waker>,
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("clients", &self.clients)
            .field("is_closed", &self.is_closed)
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

/// A client that nobody has accepted yet. Its first packets are in the inbox.
struct Incoming {
    remote: SocketAddr,
    /// The first ID is ours.
    ids: Vec<ConnectionId<'static>>,
    inbox: Arc<Inbox>,
}

/// One UDP datagram.
#[derive(Debug)]
pub(super) struct Packet {
    pub(super) from: SocketAddr,
    pub(super) local_ip: Option<IpAddr>,
    pub(super) data: BytesMut,
}

/// From the task to one connection.
#[derive(Debug)]
pub(super) struct Inbox(Mutex<Mail>);

#[derive(Debug)]
struct Mail {
    packets: VecDeque<Packet>,
    max_packets: usize,
    failure: Option<TransportError>,
    waker: Option<Waker>,
}

impl Inbox {
    fn new(max_packets: usize) -> Self {
        Self(Mutex::new(Mail {
            packets: VecDeque::new(),
            max_packets,
            failure: None,
            waker: None,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Mail> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, packet: Packet) {
        let mut mail = self.lock();
        if mail.packets.len() >= mail.max_packets {
            log::debug!("a packet is lost: its connection is too slow");
            return;
        }
        mail.packets.push_back(packet);
        if let Some(waker) = mail.waker.take() {
            waker.wake();
        }
    }

    fn fail(&self, error: &TransportError) {
        let mut mail = self.lock();
        mail.failure = Some(error.clone());
        if let Some(waker) = mail.waker.take() {
            waker.wake();
        }
    }

    pub(super) fn has_failed(&self) -> bool {
        self.lock().failure.is_some()
    }

    /// All that has come. An error: nothing will come any more.
    pub(super) fn poll(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<VecDeque<Packet>, TransportError>> {
        let mut mail = self.lock();
        if !mail.packets.is_empty() {
            return Poll::Ready(Ok(std::mem::take(&mut mail.packets)));
        }
        if let Some(error) = &mail.failure {
            return Poll::Ready(Err(error.clone()));
        }
        mail.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// The way of the packets to one connection. It ends when this is dropped.
#[derive(Debug)]
pub(super) struct Route {
    endpoint: Arc<EndpointRef>,
    ids: Vec<ConnectionId<'static>>,
    inbox: Arc<Inbox>,
}

impl Route {
    pub(super) fn inbox(&self) -> &Inbox {
        &self.inbox
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        let mut state = self.endpoint.lock();
        for id in &self.ids {
            state.routes.remove(id);
        }
        if state.is_dropped {
            state.wake_task(); // It may have been the last one.
        }
    }
}

/// The place of a client below the limit.
#[derive(Debug)]
pub(super) struct Guest(Arc<EndpointRef>);

impl Drop for Guest {
    fn drop(&mut self) {
        self.0.lock().clients -= 1;
    }
}

impl State {
    fn wake_task(&mut self) {
        if let Some(waker) = self.task.take() {
            waker.wake();
        }
    }

    fn new_id(&self) -> ConnectionId<'static> {
        loop {
            let id = rand::random::<[u8; ID_LENGTH]>();
            let id = ConnectionId::from_vec(id.to_vec());
            if !self.routes.contains_key(&id) {
                return id;
            }
        }
    }

    fn add_route(&mut self, ids: &[ConnectionId<'static>], inbox: &Arc<Inbox>) {
        for id in ids {
            self.routes.insert(id.clone(), inbox.clone());
        }
    }
}

impl EndpointRef {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn carrier(
        self: &Arc<Self>,
        quiche: quiche::Connection,
        ids: Vec<ConnectionId<'static>>,
        inbox: Arc<Inbox>,
    ) -> Box<Carrier> {
        let endpoint = self.clone();
        let route = Route {
            endpoint,
            ids,
            inbox,
        };
        let (runtime, socket) = (self.runtime.clone(), self.socket.clone());
        Box::new(Carrier::new(
            runtime,
            quiche,
            route,
            socket,
            self.local_addr,
        ))
    }

    // --- Connections begin

    fn connect(
        self: &Arc<Self>,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<Box<Carrier>, TransportError> {
        let mut state = self.lock();
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        let id = state.new_id();
        let Some(config) = &mut state.client else {
            return Err(TransportError::new("there is no configuration for clients"));
        };
        // A certificate for an address is not one for a name that looks like it.
        let address: Option<IpAddr> = server_name.parse().ok();
        let name = address.is_none().then_some(server_name);
        let mut quiche = quiche::connect(name, &id, self.local_addr, remote, config)
            .map_err(TransportError::new)?;
        if let Some(address) = address {
            check_address(quiche.as_mut(), address)?;
        }
        let ids = vec![id];
        let inbox = Arc::new(Inbox::new(MAX_RECEIVED));
        state.add_route(&ids, &inbox);
        drop(state);
        Ok(self.carrier(quiche, ids, inbox))
    }

    fn poll_accept(self: &Arc<Self>, cx: &mut Context<'_>) -> Poll<Option<(Box<Carrier>, Guest)>> {
        let mut state = self.lock();
        loop {
            let Some(incoming) = state.incoming.pop_front() else {
                if state.is_closed || state.failure.is_some() {
                    return Poll::Ready(None);
                }
                let waker = cx.waker();
                if !state.acceptors.iter().any(|known| known.will_wake(waker)) {
                    state.acceptors.push(waker.clone());
                }
                return Poll::Pending;
            };
            let Incoming { remote, ids, inbox } = incoming;
            let quiche = match &mut state.server {
                Some(config) => quiche::accept(&ids[0], None, self.local_addr, remote, config),
                None => Err(quiche::Error::InvalidState),
            };
            match quiche {
                Ok(quiche) => {
                    inbox.lock().max_packets = MAX_RECEIVED;
                    drop(state);
                    let guest = Guest(self.clone());
                    return Poll::Ready(Some((self.carrier(quiche, ids, inbox), guest)));
                }
                Err(error) => {
                    log::debug!("a connection could not be accepted: {error}");
                    state.clients -= 1;
                    for id in &ids {
                        state.routes.remove(id);
                    }
                }
            }
        }
    }

    fn on_new_client(&self, state: &mut State, header: &Header<'_>, packet: Packet) {
        if state.server.is_none() || header.ty != Type::Initial {
            return; // It belongs to a connection that has ended, or to nobody.
        }
        if !quiche::version_is_supported(header.version) {
            let mut answer = [0; MIN_PACKET];
            let result = quiche::negotiate_version(&header.scid, &header.dcid, &mut answer);
            if let Ok(length) = result {
                self.answer(&packet, &answer[..length]);
            }
            return;
        }
        // RFC 9000, 14.1: or we would send more than the address that it claims to have.
        if packet.data.len() < MIN_PACKET || header.dcid.len() < MIN_CLIENT_ID_LENGTH {
            return;
        }
        if state.is_closed || state.clients >= state.max_connections {
            log::debug!("a connection is refused");
            return self.refuse(state, packet);
        }
        let ids = vec![state.new_id(), header.dcid.clone().into_owned()];
        let inbox = Arc::new(Inbox::new(MAX_RECEIVED_EARLY));
        state.add_route(&ids, &inbox);
        state.clients += 1;
        let remote = packet.from;
        inbox.push(packet);
        state.incoming.push_back(Incoming { remote, ids, inbox });
        for waker in state.acceptors.drain(..) {
            waker.wake();
        }
    }

    /// `quiche` can only do that with a connection.
    fn refuse(&self, state: &mut State, mut packet: Packet) {
        let id = state.new_id();
        let Some(config) = &mut state.server else {
            return;
        };
        let info = RecvInfo {
            from: packet.from,
            to: self.local_addr,
        };
        let result = quiche::accept(&id, None, self.local_addr, packet.from, config).and_then(
            |mut connection| {
                connection.recv(&mut packet.data, info)?;
                // If the packet had all that the client has to say, it needs our part of
                // the handshake to understand the rest.
                self.send_all(&mut connection, &packet)?;
                connection.close(false, REFUSED, b"")?;
                self.send_all(&mut connection, &packet)
            },
        );
        if let Err(error) = result {
            log::debug!("a client was not told that it is refused: {error}");
        }
    }

    fn send_all(&self, connection: &mut quiche::Connection, packet: &Packet) -> quiche::Result<()> {
        let mut answer = [0; MIN_PACKET];
        loop {
            match connection.send(&mut answer) {
                Ok((length, _)) => self.answer(packet, &answer[..length]),
                Err(quiche::Error::Done) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    /// To a packet that belongs to no connection. If the socket is busy, the peer asks
    /// again.
    fn answer(&self, packet: &Packet, contents: &[u8]) {
        let result = self.socket.try_send(&Transmit {
            destination: packet.from,
            ecn: None,
            contents,
            segment_size: None,
            src_ip: packet.local_ip,
        });
        if let Err(error) = result {
            log::debug!("an answer was not sent: {error}");
        }
    }

    fn receive(&self, state: &mut State, mut packet: Packet) {
        let Ok(header) = Header::from_slice(&mut packet.data, ID_LENGTH) else {
            return;
        };
        match state.routes.get(&header.dcid) {
            Some(inbox) => inbox.push(packet),
            None => self.on_new_client(state, &header, packet),
        }
    }

    // --- The end

    /// Its session does not need it any more, but the peer may.
    pub(super) fn say_farewell(&self, carrier: Box<Carrier>) {
        let farewell = Farewell(carrier);
        let mut state = self.lock();
        if state.failure.is_some() {
            drop(state);
            return; // It is dropped here, when nothing is locked.
        }
        state.farewells.push(farewell);
        state.wake_task();
    }

    /// Those that are connected go on.
    fn close(&self) {
        let mut state = self.lock();
        state.is_closed = true;
        for incoming in std::mem::take(&mut state.incoming) {
            state.clients -= 1;
            for id in &incoming.ids {
                state.routes.remove(id);
            }
            let first = incoming.inbox.lock().packets.pop_front();
            if let Some(packet) = first {
                self.refuse(&mut state, packet);
            }
        }
        for waker in state.acceptors.drain(..) {
            waker.wake();
        }
    }

    /// The task has ended. Nobody may wait for it now.
    fn fail(&self, error: &TransportError) {
        let mut state = self.lock();
        if state.failure.is_some() {
            return;
        }
        state.failure = Some(error.clone());
        state.is_closed = true;
        for inbox in state.routes.values() {
            inbox.fail(error);
        }
        let incoming = std::mem::take(&mut state.incoming);
        state.clients -= incoming.len();
        for waker in state.acceptors.drain(..) {
            waker.wake();
        }
        let farewells = std::mem::take(&mut state.farewells);
        drop(state);
        drop(farewells);
    }
}

/// The task.
struct EndpointDriver {
    endpoint: Arc<EndpointRef>,
    buffer: Box<[u8]>,
}

impl Future for EndpointDriver {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        for _ in 0..ROUNDS {
            match this.receive(cx) {
                Ok(true) => {}
                Ok(false) => return this.wait(cx),
                Err(error) => {
                    log::error!("the socket has failed: {error}");
                    this.endpoint.fail(&TransportError::new(error));
                    return Poll::Ready(());
                }
            }
        }
        cx.waker().wake_by_ref();
        this.spawn_farewells();
        Poll::Pending
    }
}

/// Also if the runtime has thrown the task away.
impl Drop for EndpointDriver {
    fn drop(&mut self) {
        let error = TransportError::new("the task of the transport has ended");
        self.endpoint.fail(&error);
    }
}

impl EndpointDriver {
    fn spawn_farewells(&self) {
        let farewells = std::mem::take(&mut self.endpoint.lock().farewells);
        for farewell in farewells {
            self.endpoint.runtime.spawn(Box::pin(farewell));
        }
    }

    /// Nothing comes now.
    fn wait(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.endpoint.lock().task = Some(cx.waker().clone());
        // After that, so that none is forgotten.
        self.spawn_farewells();
        let state = self.endpoint.lock();
        // Those that say farewell have routes, too.
        if state.is_dropped && state.routes.is_empty() {
            return Poll::Ready(());
        }
        Poll::Pending
    }

    /// `false`: the socket wakes the task when there is something.
    fn receive(&mut self, cx: &mut Context<'_>) -> io::Result<bool> {
        let mut metas = [RecvMeta::default(); BATCH_SIZE];
        let size = self.buffer.len() / BATCH_SIZE;
        let mut buffers: Vec<_> = self.buffer.chunks_mut(size).map(IoSliceMut::new).collect();
        let count = match self.endpoint.socket.poll_recv(cx, &mut buffers, &mut metas) {
            Poll::Pending => return Ok(false),
            Poll::Ready(Ok(count)) => count,
            Poll::Ready(Err(error)) => {
                return match error.kind() {
                    // Somebody has no socket there. Anybody can say that, so QUIC has to
                    // find out itself.
                    io::ErrorKind::ConnectionReset => Ok(true),
                    _ => Err(error),
                };
            }
        };
        let mut state = self.endpoint.lock();
        for (meta, buffer) in metas.iter().zip(&buffers).take(count) {
            let mut data = BytesMut::from(&buffer[..meta.len]);
            while !data.is_empty() {
                let length = meta.stride.clamp(1, data.len());
                let packet = Packet {
                    from: meta.addr,
                    local_ip: meta.dst_ip,
                    data: data.split_to(length),
                };
                self.endpoint.receive(&mut state, packet);
            }
        }
        Ok(true)
    }
}

/// The certificate of the server has to be for this address.
fn check_address(tls: &mut SslRef, address: IpAddr) -> Result<(), TransportError> {
    if tls.ssl_context().has_x509_support() {
        let result = tls.verify_param_mut().set_ip(address);
        return result.map_err(TransportError::new);
    }
    // Whoever trusts everybody does not care.
    if tls.verify_mode() == SslVerifyMode::NONE {
        return Ok(());
    }
    Err(TransportError::new(
        "the certificate of an IP address can only be checked with a TLS context of `boring`",
    ))
}
