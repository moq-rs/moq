//! As the file of the same name for `quinn`: a client and a server on two ends of a link.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use moqt::mode::Mode;
use moqt::proto::Version;
use moqt::transport::quic::quiche::QuicheTransport;
use moqt::transport::quic::quiche::quiche::Config as TransportConfig;
use moqt::{Config, Error, MoQTSession, Runtime, Transport};

use crate::common::network::{Link, Pipe, Rng};
use crate::common::runtime::{Slot, TestRuntime};
use crate::kind::{Kind, client_config, server_config};
pub use crate::kind::{NO_PATH, Reason, SERVER_CHOOSES_VERSION, few_streams, reason};

pub const CLIENT: &str = "192.0.2.1:50000";
pub const SERVER: &str = "192.0.2.2:4433";
pub const NAME: &str = "relay.test";
pub const URI: &str = "moqt://relay.test:4433";

/// How long something takes that takes much longer than a connection without traffic.
pub const LONG: Duration = Duration::from_secs(12);
/// What the computer may add to a latency.
pub const SLACK: Duration = Duration::from_millis(100);
/// The percentage of objects that a full link does not lose at first. `quiche` loses more
/// than `quinn` before it slows down.
pub const FIRST_TRY: usize = 60;
/// The percentage of objects for which this is also true if they are small and rare. One
/// lost packet holds up all of its stream that follows within a round trip.
pub const NEARLY_ALL: usize = 95;
/// Tests that try very many things try only each so many of them.
pub const STRIDE: usize = 13;
pub fn no_datagrams(config: &mut TransportConfig) {
    config.enable_dgram(false, 0, 0);
}

/// A connection without traffic is lost after 5 seconds.
pub fn impatient(config: &mut TransportConfig) {
    config.set_max_idle_timeout(5_000);
}

/// 30,000 bytes for each stream.
pub fn small_windows(config: &mut TransportConfig) {
    config.set_initial_max_stream_data_uni(30_000);
    config.set_initial_max_stream_data_bidi_local(30_000);
    config.set_initial_max_stream_data_bidi_remote(30_000);
    config.set_max_stream_window(30_000);
}

pub fn address(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

/// Two files, for a certificate and its key: `quiche` only takes files. They go when this is
/// dropped. Several test programs may run at once, so each one has its own.
pub struct Certificate {
    cert: String,
    key: String,
}

impl Certificate {
    pub fn new() -> Self {
        static MADE: OnceLock<(String, String)> = OnceLock::new();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (cert, key) = MADE.get_or_init(|| {
            let made = rcgen::generate_simple_self_signed([NAME.to_owned()]).unwrap();
            (made.cert.pem(), made.signing_key.serialize_pem())
        });
        let (id, next) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let write = |kind, contents: &str| {
            let folder = env!("CARGO_TARGET_TMPDIR");
            let path = format!("{folder}/simulation-{id}-{next}.{kind}.pem");
            std::fs::write(&path, contents).unwrap();
            path
        };
        Self {
            cert: write("cert", cert),
            key: write("key", key),
        }
    }

    /// For a client.
    pub fn trust(&self, config: &mut TransportConfig) {
        config.load_verify_locations_from_file(&self.cert).unwrap();
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cert);
        let _ = std::fs::remove_file(&self.key);
    }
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
    pub client_transport: fn(&mut TransportConfig),
    pub server_transport: fn(&mut TransportConfig),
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
            client_transport: |_| {},
            server_transport: |_| {},
            uri: URI,
        }
    }
}

pub struct Simulation {
    pub options: Options,
    pub runtime: TestRuntime,
    pub client: Kind,
    pub server: Arc<Kind>,
    /// Where the client looks for the server.
    pub server_address: SocketAddr,
}

impl Simulation {
    pub fn new(options: &Options) -> Self {
        let mut rng = Rng(options.seed);
        let runtime = TestRuntime::in_real_time();
        let start = runtime.now();
        let certificate = Certificate::new();

        let mut config = server_config(&options.server_versions).unwrap();
        config
            .load_cert_chain_from_pem_file(&certificate.cert)
            .unwrap();
        config
            .load_priv_key_from_pem_file(&certificate.key)
            .unwrap();
        (options.server_transport)(&mut config);
        let dyn_runtime: Arc<dyn Runtime> = Arc::new(runtime.clone());
        let socket = runtime.socket(address(SERVER));
        let server = QuicheTransport::new(dyn_runtime.clone(), socket, None, Some(config));

        let mut config = client_config(&options.client_versions).unwrap();
        certificate.trust(&mut config);
        (options.client_transport)(&mut config);
        let socket = runtime.socket(address(CLIENT));
        let client = QuicheTransport::new(dyn_runtime.clone(), socket, None, None).unwrap();
        client.set_client_config(config);
        let kind = |quic, versions: &[_]| crate::kind::kind(dyn_runtime.clone(), quic, versions);
        let client = kind(client, &options.client_versions);
        let server = kind(server.unwrap(), &options.server_versions);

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
        }
    }

    pub fn dyn_runtime(&self) -> Arc<dyn Runtime> {
        Arc::new(self.runtime.clone())
    }

    pub fn connect(&self) -> impl Future<Output = Result<MoQTSession, Error>> + Send + '_ {
        self.connect_as()
    }

    pub fn connect_as<M: Mode>(
        &self,
    ) -> impl Future<Output = Result<MoQTSession<M>, Error>> + Send + '_ {
        let config = self.options.client.clone();
        let (runtime, addr) = (self.dyn_runtime(), self.server_address);
        MoQTSession::connect(runtime, &self.client, addr, self.options.uri, config)
    }

    /// `None`: the server is closed.
    pub fn accept(
        &self,
    ) -> impl Future<Output = Option<Result<MoQTSession, Error>>> + Send + 'static + use<> {
        self.accept_as()
    }

    pub fn accept_as<M: Mode>(
        &self,
    ) -> impl Future<Output = Option<Result<MoQTSession<M>, Error>>> + Send + 'static + use<M> {
        let (server, runtime) = (self.server.clone(), self.dyn_runtime());
        let config = self.options.server.clone();
        async move {
            let connection = server.accept().await?;
            Some(MoQTSession::accept(runtime, connection, config).await)
        }
    }

    /// In the background, until the server is closed.
    pub fn accept_all(&self, serve: impl Fn(Result<MoQTSession, Error>) + Send + Sync + 'static) {
        let (server, runtime) = (self.server.clone(), self.dyn_runtime());
        let config = self.options.server.clone();
        self.runtime.spawn(Box::pin(async move {
            while let Some(connection) = server.accept().await {
                serve(MoQTSession::accept(runtime.clone(), connection, config.clone()).await);
            }
        }));
    }

    /// The client and the server.
    pub fn sessions(&self) -> (MoQTSession, MoQTSession) {
        self.sessions_as()
    }

    pub fn sessions_as<C: Mode, S: Mode>(&self) -> (MoQTSession<C>, MoQTSession<S>) {
        let both = self.runtime.block_on(async {
            let accepted = Arc::new(Slot::default());
            let (accept, same) = (self.accept_as(), accepted.clone());
            self.runtime.spawn(Box::pin(async move {
                same.set(accept.await);
            }));
            (self.connect_as().await, accepted.get().await)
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
