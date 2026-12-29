use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker, ready};
use std::time::Duration;

use moqp::Version;
use tokio::runtime::Handle;
use web_transport_quiche::Settings;
use web_transport_quiche::ez::{ClientBuilder, DefaultMetrics, Incoming, Server, ServerBuilder};

use super::connection::{Begin, QuicheWebTransportConnection};
use crate::transport::common::guests::{Acceptors, Guest, MAX_CONNECTIONS, lock};
use crate::transport::common::streams::Later;
use crate::transport::web_transport::request;
use crate::transport::{Connection, Transport};
use crate::{MoQUri, Runtime, TransportError};

/// Streams of each kind that the peer can have open.
const MAX_STREAMS: u64 = 1024;

/// Received data of one stream that waits in the library.
const STREAM_WINDOW: u64 = 1 << 20;

/// The same for the whole connection. It is much more than the session holds itself,
/// so that streams that nobody reads do not hold up the control messages.
const RECEIVE_WINDOW: u64 = 128 << 20;

/// Datagrams of the application that wait, in each direction.
const MAX_DATAGRAMS: usize = 1024;

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// What Ethernet can carry, without the headers of IP and UDP.
const MAX_PACKET: usize = 1472;
/// The same with IPv6.
const MAX_SENT_PACKET: usize = 1452;

/// `H3_REQUEST_REJECTED`: we have done nothing for this client.
const REJECTED: u64 = 0x10b;

/// The settings of the library that suit MOQT, for clients and servers.
pub fn settings() -> Settings {
    let mut settings = Settings::default();
    settings.max_idle_timeout = Some(IDLE_TIMEOUT);
    settings.initial_max_streams_uni = MAX_STREAMS;
    settings.initial_max_streams_bidi = MAX_STREAMS;
    settings.initial_max_stream_data_uni = STREAM_WINDOW;
    settings.initial_max_stream_data_bidi_local = STREAM_WINDOW;
    settings.initial_max_stream_data_bidi_remote = STREAM_WINDOW;
    settings.max_stream_window = STREAM_WINDOW;
    settings.initial_max_data = RECEIVE_WINDOW;
    settings.max_connection_window = RECEIVE_WINDOW;
    settings.enable_dgram = true;
    settings.dgram_recv_max_queue_len = MAX_DATAGRAMS;
    settings.dgram_send_max_queue_len = MAX_DATAGRAMS;
    settings.max_recv_udp_payload_size = MAX_PACKET;
    settings.max_send_udp_payload_size = MAX_SENT_PACKET;
    settings.discover_path_mtu = true;
    settings.verify_peer = true; // Without this, a client trusts everybody.
    settings
}

/// For a client, with these settings. It trusts whom the system trusts, unless told
/// otherwise.
pub fn client_builder() -> ClientBuilder {
    ClientBuilder::new()
        .with_settings(settings())
        .with_keep_alive(KEEP_ALIVE)
}

/// For a server, with these settings. It still needs an address, and a certificate with its
/// key.
pub fn server_builder() -> ServerBuilder<DefaultMetrics> {
    ServerBuilder::default()
        .with_settings(settings())
        .with_keep_alive(KEEP_ALIVE)
}

type Builder = Box<dyn Fn() -> io::Result<ClientBuilder> + Send + Sync>;

/// WebTransport on `web-transport-quiche`. It is either a client or a server.
pub struct QuicheWebTransport {
    runtime: Arc<dyn Runtime>,
    versions: Arc<[Version]>,
    client: Option<Builder>,
    server: Mutex<Option<Accept>>,
    local: Option<SocketAddr>,
    acceptors: Arc<Acceptors>,
    /// Of clients, as long as their `QuicheWebTransportConnection` is there.
    connections: Arc<AtomicUsize>,
    max_connections: AtomicUsize,
}

impl fmt::Debug for QuicheWebTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicheWebTransport")
            .field("versions", &self.versions)
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl QuicheWebTransport {
    /// For clients. It offers these versions, and the server chooses.
    ///
    /// Each connection has a socket of its own, so `builder` is called for each. It usually
    /// begins with [`client_builder`]. Its `with_server_name` has no effect: the name is that
    /// of the URI.
    ///
    /// If the host of the URI is an IP address, the library does not find it in a
    /// certificate, and refuses the server. That needs a name, or the hash of the
    /// certificate, with `ClientBuilder::with_server_certificate_hashes`.
    pub fn client(
        runtime: Arc<dyn Runtime>,
        builder: impl Fn() -> io::Result<ClientBuilder> + Send + Sync + 'static,
        versions: &[Version],
    ) -> Self {
        Self::new(runtime, versions, Some(Box::new(builder)), None)
    }

    /// For a server, that usually comes from [`server_builder`]. If a client offers several
    /// of these versions, the first one here wins.
    pub fn server(runtime: Arc<dyn Runtime>, server: Server, versions: &[Version]) -> Self {
        Self::new(runtime, versions, None, Some(server))
    }

    fn new(
        runtime: Arc<dyn Runtime>,
        versions: &[Version],
        client: Option<Builder>,
        server: Option<Server>,
    ) -> Self {
        Self {
            runtime,
            versions: versions.into(),
            client,
            local: server
                .as_ref()
                .and_then(|server| server.local_addrs().first().copied()),
            server: Mutex::new(server.map(Accept::new)),
            acceptors: Arc::default(),
            connections: Arc::default(),
            max_connections: AtomicUsize::new(MAX_CONNECTIONS),
        }
    }

    /// How many clients may be connected. More are refused when `accept` finds them. The
    /// default is 1024.
    pub fn set_max_connections(&self, max_connections: usize) {
        self.max_connections
            .store(max_connections, Ordering::Relaxed);
    }

    fn poll_next(&self) -> Poll<Option<Incoming>> {
        let waker = Waker::from(self.acceptors.clone());
        let mut server = lock(&self.server);
        let Some(accept) = &mut *server else {
            return Poll::Ready(None);
        };
        let next = ready!(accept.poll(&mut Context::from_waker(&waker)));
        if next.is_none() {
            *server = None;
        }
        Poll::Ready(next)
    }

    /// The next connection of a client, before its handshake. `None`: there will be no
    /// more. If the future is dropped, no connection is lost.
    pub async fn accept(&self) -> Option<Box<dyn Connection>> {
        std::future::poll_fn(|cx| self.poll_accept(cx)).await
    }
}

impl Transport for QuicheWebTransport {
    fn connect(
        &self,
        remote: SocketAddr,
        uri: &MoQUri,
    ) -> Result<Box<dyn Connection>, TransportError> {
        let Some(builder) = &self.client else {
            return Err(TransportError::new("this transport is only for a server"));
        };
        // Without it, the library panics.
        Handle::try_current().map_err(TransportError::new)?;
        let builder = builder().map_err(TransportError::new)?;
        let begin = Begin::Client {
            builder: Box::new(builder.with_server_name(uri.host())),
            remote,
            request: Box::new(request(uri, &self.versions)?),
        };
        let runtime = self.runtime.clone();
        let connection = QuicheWebTransportConnection::new(runtime, begin, None);
        Ok(Box::new(connection))
    }

    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<Option<Box<dyn Connection>>> {
        loop {
            // Before the look at the server, or `close` could come between them.
            self.acceptors.register(cx.waker());
            let Some(incoming) = ready!(self.poll_next()) else {
                self.acceptors.wake_by_ref(); // Those of the others, too.
                return Poll::Ready(None);
            };
            let max_connections = self.max_connections.load(Ordering::Relaxed);
            let Some(guest) = Guest::new(&self.connections, max_connections) else {
                log::debug!("a connection is refused");
                incoming.reject(REJECTED, "");
                continue;
            };
            let begin = Begin::Server {
                incoming: Box::new(incoming),
                versions: self.versions.clone(),
            };
            let runtime = self.runtime.clone();
            let connection = QuicheWebTransportConnection::new(runtime, begin, Some(guest));
            return Poll::Ready(Some(Box::new(connection)));
        }
    }

    /// Only a server has one. A client has a socket for each connection.
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.local.ok_or_else(|| io::ErrorKind::Unsupported.into())
    }

    /// The socket stays until the last connection has ended.
    fn close(&self) {
        let server = lock(&self.server).take();
        drop(server);
        self.acceptors.wake_by_ref();
    }
}

impl Drop for QuicheWebTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Holds the server while it waits, and gives it back with the next client.
struct Accept(Later<(Server, io::Result<Option<Incoming>>)>);

impl Accept {
    fn new(mut server: Server) -> Self {
        Self(Box::pin(async move {
            let next = server.accept().await;
            (server, next)
        }))
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Incoming>> {
        let (server, next) = ready!(self.0.as_mut().poll(cx));
        *self = Self::new(server);
        Poll::Ready(next.unwrap_or_else(|error| {
            log::warn!("the socket has failed: {error}");
            None
        }))
    }
}
