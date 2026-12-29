use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use quinn::{ClientConfig, Endpoint, EndpointConfig, Incoming, Runtime, ServerConfig};

use super::connection::QuinnConnection;
use crate::transport::{Connection, Transport};
use crate::{MoQUri, TransportError};

/// Of clients that connect to us.
const MAX_CONNECTIONS: usize = 1024;

/// QUIC on one UDP socket. A client and a server can share it, and any number of
/// connections.
///
/// `quinn` has a task for the socket and one for each connection. They go on after the
/// transport is dropped, until the last connection has ended.
#[derive(Debug)]
pub struct QuinnTransport {
    runtime: Arc<dyn Runtime>,
    endpoint: Endpoint,
    client: Mutex<Option<ClientConfig>>,
    accept: Mutex<Accept>,
    acceptors: Arc<Acceptors>,
    /// Of clients, as long as their `QuinnConnection` is there.
    connections: Arc<AtomicUsize>,
    max_connections: AtomicUsize,
    is_closed: AtomicBool,
}

impl QuinnTransport {
    /// For clients, on this address. Port 0 is any free one. `config` comes from
    /// `client_config`.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ClientConfig,
    ) -> io::Result<Self> {
        let transport = Self::bind(runtime, local, None)?;
        transport.set_client_config(config);
        Ok(transport)
    }

    /// For a server, on this address. `config` comes from `server_config`.
    pub fn server(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        config: ServerConfig,
    ) -> io::Result<Self> {
        Self::bind(runtime, local, Some(config))
    }

    fn bind(
        runtime: Arc<dyn Runtime>,
        local: SocketAddr,
        server: Option<ServerConfig>,
    ) -> io::Result<Self> {
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        let config = EndpointConfig::default();
        let endpoint = Endpoint::new_with_abstract_socket(config, server, socket, runtime.clone())?;
        Ok(Self::new(runtime, endpoint))
    }

    /// With an endpoint that is there already, on the same runtime. If it has a client
    /// configuration, it can connect. If it has one for a server, it can accept: then
    /// nobody else should accept its connections.
    pub fn new(runtime: Arc<dyn Runtime>, endpoint: Endpoint) -> Self {
        Self {
            runtime,
            accept: Mutex::new(Accept::new(endpoint.clone())),
            endpoint,
            client: Mutex::new(None),
            acceptors: Arc::default(),
            connections: Arc::default(),
            max_connections: AtomicUsize::new(MAX_CONNECTIONS),
            is_closed: AtomicBool::new(false),
        }
    }

    /// For statistics, and for what has no method here.
    pub fn quinn(&self) -> &Endpoint {
        &self.endpoint
    }

    /// From now on it can connect, too.
    pub fn set_client_config(&self, config: ClientConfig) {
        *lock(&self.client) = Some(config);
    }

    /// How many clients may be connected. More are refused before their handshake, when
    /// `accept` finds them. The default is 1024. How many wait for `accept` is up to
    /// `ServerConfig::max_incoming`.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.max_connections
            .store(max_connections, Ordering::Relaxed);
    }

    /// The same as `Transport::connect`, for a layer on top of QUIC. `server_name` is
    /// what the certificate must be for.
    pub fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<QuinnConnection, TransportError> {
        let config = lock(&self.client).clone();
        let connecting = match config {
            Some(config) => self.endpoint.connect_with(config, remote, server_name),
            None => self.endpoint.connect(remote, server_name),
        };
        let connecting = connecting.map_err(TransportError::new)?;
        Ok(QuinnConnection::new(self.runtime.clone(), connecting, None))
    }

    /// The same as `Transport::poll_accept`, for a layer on top of QUIC.
    pub fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuinnConnection>> {
        loop {
            // Before the look at `is_closed`, or `close` could come between them.
            self.acceptors.register(cx.waker());
            if self.is_closed.load(Ordering::SeqCst) {
                return Poll::Ready(None);
            }
            let incoming = match self.poll_next() {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Ready(Some(incoming)) => incoming,
            };
            let max_connections = self.max_connections.load(Ordering::Relaxed);
            let Some(guest) = Guest::new(&self.connections, max_connections) else {
                log::debug!("a connection is refused");
                incoming.refuse();
                continue;
            };
            match incoming.accept() {
                Ok(connecting) => {
                    let runtime = self.runtime.clone();
                    let connection = QuinnConnection::new(runtime, connecting, Some(guest));
                    return Poll::Ready(Some(connection));
                }
                Err(error) => log::debug!("a connection could not be accepted: {error}"),
            }
        }
    }

    fn poll_next(&self) -> Poll<Option<Incoming>> {
        let waker = Waker::from(self.acceptors.clone());
        lock(&self.accept).poll(&mut Context::from_waker(&waker))
    }

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        std::future::poll_fn(|cx| self.poll_accept(cx)).await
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
        self.endpoint.local_addr()
    }

    /// `Endpoint::close` would end those that are there, too.
    fn close(&self) {
        if self.is_closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.endpoint.set_server_config(None);
        while let Poll::Ready(Some(incoming)) = self.poll_next() {
            incoming.refuse();
        }
        self.acceptors.wake_by_ref();
    }
}

impl Drop for QuinnTransport {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type NextIncoming = Pin<Box<dyn Future<Output = Option<Incoming>> + Send>>;

/// `quinn` wakes only as long as the future of its `accept` is there, so there has to be
/// one all the time.
struct Accept {
    endpoint: Endpoint,
    next: NextIncoming,
}

impl std::fmt::Debug for Accept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Accept").finish_non_exhaustive()
    }
}

impl Accept {
    fn new(endpoint: Endpoint) -> Self {
        let next = Self::next(&endpoint);
        Self { endpoint, next }
    }

    fn next(endpoint: &Endpoint) -> NextIncoming {
        let endpoint = endpoint.clone();
        Box::pin(async move { endpoint.accept().await })
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Incoming>> {
        let next = self.next.as_mut().poll(cx);
        if next.is_ready() {
            self.next = Self::next(&self.endpoint);
        }
        next
    }
}

/// All tasks that wait for a client. Any of them may poll the future that they share.
#[derive(Debug, Default)]
struct Acceptors(Mutex<Vec<Waker>>);

impl Acceptors {
    fn register(&self, waker: &Waker) {
        let mut wakers = lock(&self.0);
        if !wakers.iter().any(|known| known.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }
}

impl Wake for Acceptors {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let wakers = std::mem::take(&mut *lock(&self.0));
        wakers.into_iter().for_each(Waker::wake);
    }
}

/// The place of a client below the limit.
#[derive(Debug)]
pub(super) struct Guest(Arc<AtomicUsize>);

impl Guest {
    fn new(connections: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let count = connections.fetch_add(1, Ordering::Relaxed);
        let guest = Self(connections.clone()); // Gives the place back if there is none.
        (count < max).then_some(guest)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
