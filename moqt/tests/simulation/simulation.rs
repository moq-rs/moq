//! A client and a server on two ends of a simulated link. Everything between the
//! handles of the applications and the wire is the code that production uses.

use std::error::Error as _;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use moqt::proto::{Timed, TransportAction, TransportInput, Version};
use moqt::transport::quic::quinn::quinn::{
    ConnectionError, ConnectionId, ConnectionIdGenerator, Endpoint, EndpointConfig, PathStats,
    TransportConfig, VarInt,
};
use moqt::transport::quic::quinn::rustls::{self, pki_types};
use moqt::transport::quic::quinn::{
    QuinnConnection, QuinnTransport, client_config, server_config, transport_config,
};
use moqt::{Config, Connected, Connection, Error, MoQSession, Runtime, Transport, TransportError};
use pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::network::{Link, Pipe, Rng};
use crate::runtime::{Slot, TestRuntime};

pub const CLIENT: &str = "192.0.2.1:50000";
pub const SERVER: &str = "192.0.2.2:4433";
pub const NAME: &str = "relay.test";
pub const URI: &str = "moqt://relay.test:4433";

/// How long something takes that takes much longer than a connection without traffic.
pub const LONG: Duration = Duration::from_secs(100);
/// What the computer may add to a latency.
pub const SLACK: Duration = Duration::ZERO;
/// The percentage of objects that a full link does not lose at first.
pub const FIRST_TRY: usize = 90;
/// The percentage of objects for which this is also true if they are small and rare.
pub const NEARLY_ALL: usize = 100;
/// Tests that try very many things try only each so many of them.
pub const STRIDE: usize = 1;
/// If both sides know several versions, the server takes the first one of its own.
pub const SERVER_CHOOSES_VERSION: bool = true;

pub fn few_streams() -> TransportConfig {
    let mut config = transport_config();
    // One is the control stream.
    config.max_concurrent_uni_streams(3_u8.into());
    config
}

pub fn no_datagrams() -> TransportConfig {
    let mut config = transport_config();
    config.datagram_receive_buffer_size(None);
    config
}

/// A connection without traffic is lost after 5 seconds.
pub fn impatient() -> TransportConfig {
    let mut config = transport_config();
    config
        .keep_alive_interval(Some(Duration::from_secs(1)))
        .max_idle_timeout(Some(VarInt::from_u32(5_000).into()));
    config
}

/// 30,000 bytes for each stream.
pub fn small_windows() -> TransportConfig {
    let mut config = transport_config();
    config.stream_receive_window(30_000u32.into());
    config
}

/// Why QUIC has given up.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    NoCommonVersion,
    Refused,
    WrongCertificate,
    TimedOut,
    SocketFailed,
    Other,
}

pub fn reason(error: &Error) -> Reason {
    let Error::Transport(error) = error else {
        panic!("{error:?}");
    };
    let error: &ConnectionError = error.source().unwrap().downcast_ref().unwrap();
    match error {
        ConnectionError::ConnectionClosed(close) => match u64::from(close.error_code) {
            2 => Reason::Refused,
            0x178 => Reason::NoCommonVersion,
            _ => Reason::Other,
        },
        ConnectionError::TransportError(error) if u64::from(error.code) >= 0x100 => {
            Reason::WrongCertificate
        }
        // `quinn` only logs what the socket says.
        ConnectionError::TransportError(_) => Reason::SocketFailed,
        ConnectionError::TimedOut => Reason::TimedOut,
        _ => Reason::Other,
    }
}

pub fn address(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

/// Always the same one, so that the handshake has always the same size.
pub fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    static CERTIFICATE: OnceLock<CertificateDer<'static>> = OnceLock::new();
    // PKCS #8 for an Ed25519 key, which is any 32 bytes.
    let mut key = vec![
        0x30, 0x2e, 2, 1, 0, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 4, 0x22, 4, 0x20,
    ];
    key.extend([7; 32]);
    let key = PrivatePkcs8KeyDer::from(key);
    let certificate = CERTIFICATE.get_or_init(|| {
        let key = rcgen::KeyPair::try_from(&key).unwrap();
        let params = rcgen::CertificateParams::new(vec![NAME.to_owned()]).unwrap();
        params.self_signed(&key).unwrap().into()
    });
    (certificate.clone(), key.into())
}

#[derive(Clone)]
pub struct Options {
    pub seed: u64,
    pub client_versions: Vec<Version>,
    pub server_versions: Vec<Version>,
    pub up: Link,
    pub down: Link,
    pub client: Config,
    pub server: Config,
    pub client_transport: fn() -> TransportConfig,
    pub server_transport: fn() -> TransportConfig,
    /// What the client wants to have.
    pub uri: &'static str,
}

impl Options {
    pub fn new(version: Version) -> Self {
        Self {
            seed: 1,
            client_versions: vec![version],
            server_versions: Version::ALL.to_vec(),
            up: Link::default(),
            down: Link::default(),
            client: Config::default(),
            server: Config::default(),
            client_transport: transport_config,
            server_transport: transport_config,
            uri: URI,
        }
    }
}

pub struct Simulation {
    pub options: Options,
    pub runtime: TestRuntime,
    pub client: QuinnTransport,
    pub server: Arc<QuinnTransport>,
    /// Where the client looks for the server.
    pub server_address: SocketAddr,
    /// Of the connection that was accepted last, for the statistics of QUIC.
    pub server_path: Arc<Mutex<PathStats>>,
}

/// A layer on top of QUIC.
#[derive(Debug)]
struct Watched {
    connection: QuinnConnection,
    path: Arc<Mutex<PathStats>>,
}

impl Connection for Watched {
    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        self.connection.poll_connected(cx)
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        if let Some(quinn) = self.connection.quinn() {
            *self.path.lock().unwrap() = quinn.stats().path;
        }
        self.connection.poll_read(cx)
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        self.connection.handle_write(action);
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.connection.poll_closed(cx)
    }

    fn error(&self) -> Option<TransportError> {
        self.connection.error()
    }
}

/// Always the same ones.
struct ConnectionIds(Rng);

impl ConnectionIdGenerator for ConnectionIds {
    fn generate_cid(&mut self) -> ConnectionId {
        ConnectionId::new(&self.0.next().to_le_bytes())
    }

    fn cid_len(&self) -> usize {
        8
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

impl Simulation {
    pub fn new(options: &Options) -> Self {
        let mut rng = Rng(options.seed);
        let runtime = TestRuntime::new();
        let start = runtime.now();
        let mut endpoint_config = || {
            let mut config = EndpointConfig::default();
            let key = rng.next();
            config
                .rng_seed(Some(rng.seed()))
                .cid_generator(move || Box::new(ConnectionIds(Rng(key))));
            config
        };
        let (client_endpoint, server_endpoint) = (endpoint_config(), endpoint_config());
        let dyn_runtime: Arc<dyn Runtime> = Arc::new(runtime.clone());
        let transport = |config, server, local| {
            let socket = runtime.socket(address(local));
            let runtime = dyn_runtime.clone();
            let endpoint =
                Endpoint::new_with_abstract_socket(config, server, socket, runtime.clone());
            QuinnTransport::new(runtime, endpoint.unwrap())
        };

        let (certificate, key) = certificate();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();
        let quic =
            server_config(tls, &options.server_versions, (options.server_transport)()).unwrap();
        let server = transport(server_endpoint, Some(quic), SERVER);

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic =
            client_config(tls, &options.client_versions, (options.client_transport)()).unwrap();
        let client = transport(client_endpoint, None, CLIENT);
        client.set_client_config(quic);

        {
            let mut world = runtime.world();
            let (client, server) = (address(CLIENT), address(SERVER));
            let up = Pipe::new(start, options.up, Rng(rng.next()));
            world.pipes.insert((client, server), up);
            let down = Pipe::new(start, options.down, Rng(rng.next()));
            world.pipes.insert((server, client), down);
        }
        Self {
            options: options.clone(),
            runtime,
            client,
            server: Arc::new(server),
            server_address: address(SERVER),
            server_path: Arc::default(),
        }
    }

    pub fn dyn_runtime(&self) -> Arc<dyn Runtime> {
        Arc::new(self.runtime.clone())
    }

    pub fn connect(&self) -> impl Future<Output = Result<MoQSession, Error>> + Send + '_ {
        let config = self.options.client.clone();
        let (runtime, addr) = (self.dyn_runtime(), self.server_address);
        MoQSession::connect(runtime, &self.client, addr, self.options.uri, config)
    }

    /// `None`: the server is closed.
    pub fn accept(
        &self,
    ) -> impl Future<Output = Option<Result<MoQSession, Error>>> + Send + 'static + use<> {
        let (server, runtime) = (self.server.clone(), self.dyn_runtime());
        let (config, path) = (self.options.server.clone(), self.server_path.clone());
        async move {
            let connection = poll_fn(|cx| server.poll_incoming(cx)).await?;
            let connection = Box::new(Watched { connection, path });
            Some(MoQSession::accept(runtime, connection, config).await)
        }
    }

    /// In the background, until the server is closed.
    pub fn accept_all(&self, serve: impl Fn(Result<MoQSession, Error>) + Send + Sync + 'static) {
        let (server, runtime) = (self.server.clone(), self.dyn_runtime());
        let config = self.options.server.clone();
        self.runtime.spawn(Box::pin(async move {
            while let Some(connection) = server.accept().await {
                serve(MoQSession::accept(runtime.clone(), connection, config.clone()).await);
            }
        }));
    }

    /// The client and the server.
    pub fn sessions(&self) -> (MoQSession, MoQSession) {
        let both = self.runtime.block_on(async {
            let accepted = Arc::new(Slot::default());
            let (accept, same) = (self.accept(), accepted.clone());
            self.runtime.spawn(Box::pin(async move {
                same.set(accept.await);
            }));
            (self.connect().await, accepted.get().await)
        });
        (both.0.unwrap(), both.1.unwrap().unwrap())
    }

    pub fn up<T>(&self, action: impl FnOnce(&mut Pipe) -> T) -> T {
        let mut world = self.runtime.world();
        let path = (address(CLIENT), address(SERVER));
        action(world.pipes.get_mut(&path).unwrap())
    }

    pub fn down<T>(&self, action: impl FnOnce(&mut Pipe) -> T) -> T {
        let mut world = self.runtime.world();
        let path = (address(SERVER), address(CLIENT));
        action(world.pipes.get_mut(&path).unwrap())
    }

    /// Nothing is left behind: every task ends, and with them the sockets.
    pub fn finish(self) {
        let runtime = self.runtime.clone();
        self.server.close(); // Somebody may still wait for a connection.
        drop(self);
        runtime.finish();
    }
}
