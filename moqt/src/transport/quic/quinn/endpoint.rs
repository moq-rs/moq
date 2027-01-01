//! An endpoint of `quinn` as a transport.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use quinn::{ClientConfig, Endpoint, EndpointConfig, Incoming, Runtime, ServerConfig};

use super::connection::QuinnConnection;
use crate::transport::common::guests::{Acceptors, Guest, MAX_CONNECTIONS, lock};
use crate::transport::quic::QuicTransport;
use crate::transport::{Connection, Transport};
use crate::{MoQUri, TransportError};

/// QUIC on one UDP socket, for any number of connections. A client and a server can share it.
///
/// `quinn` has a task for the socket and one for each connection. They go on after the transport is
/// dropped, until the last connection has ended.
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
        config: ClientConfig,
    ) -> io::Result<Self> {
        let transport = Self::bind(runtime, local, None)?;
        transport.set_client_config(config);
        Ok(transport)
    }

    /// Creates a transport for a server on this local address.
    ///
    /// `config` comes from [`server_config`](super::server_config). With
    /// [`set_client_config`](Self::set_client_config), it can also connect.
    ///
    /// # Errors
    ///
    /// Fails if the socket cannot be bound.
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

    /// Creates a transport from an endpoint, which has to be on the same runtime.
    ///
    /// It can connect if the endpoint has a client configuration, and accept if it has one for a
    /// server. Nobody else should accept connections of the endpoint then.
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

    /// Returns the endpoint of `quinn`, for its statistics and for what has no method here.
    pub fn quinn(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Sets the configuration for new connections to servers. From now on, the transport can
    /// connect.
    pub fn set_client_config(&self, config: ClientConfig) {
        *lock(&self.client) = Some(config);
    }

    /// Sets how many clients may be connected at the same time. The default is 1024.
    ///
    /// More of them are refused before their handshake, when `accept` finds them. How many may wait
    /// for `accept` is up to `ServerConfig::max_incoming`.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.max_connections
            .store(max_connections, Ordering::Relaxed);
    }

    /// Begins to connect, for a layer on top of QUIC. An application uses [`Transport::connect`].
    ///
    /// The certificate must be for `server_name`.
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

    /// Returns the next connection that a client has opened, for a layer on top of QUIC. An
    /// application uses [`accept`](Self::accept).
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

    /// Waits for the next connection of a client. It has not begun its handshake yet:
    /// [`MoQTSession::accept`](crate::MoQTSession::accept) does that. Returns `None` when there will
    /// be no more.
    ///
    /// If the future is dropped, no connection is lost.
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

impl QuicTransport for QuinnTransport {
    type Connection = QuinnConnection;

    fn open(
        &self,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<QuinnConnection, TransportError> {
        self.open(remote, server_name)
    }

    fn poll_incoming(&self, cx: &mut Context<'_>) -> Poll<Option<QuinnConnection>> {
        self.poll_incoming(cx)
    }

    fn set_max_connections(&self, max_connections: usize) {
        self.set_max_connections(max_connections);
    }
}

impl Drop for QuinnTransport {
    fn drop(&mut self) {
        self.close();
    }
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
