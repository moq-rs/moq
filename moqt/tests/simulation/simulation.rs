//! A client and a server on two ends of a simulated link. Everything between the
//! commands of the applications and the wire is the code that production uses.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use moqt::proto::{Command, Error, Event, MoQSettings, Setup, Timed, TrackData, Version};
use moqt::transport::quinn::quinn_proto::{
    Endpoint, EndpointConfig, HashedConnectionIdGenerator, TransportConfig,
};
use moqt::transport::quinn::rustls::{self, pki_types};
use moqt::transport::quinn::{QuinnTransport, client_config, server_config, transport_config};
use moqt::{MoQClient, MoQServer, SessionId};
use pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sansio::Protocol;

use crate::network::{Link, Pipe, Rng};

pub const CLIENT: &str = "192.0.2.1:50000";
pub const SERVER: &str = "192.0.2.2:4433";
pub const NAME: &str = "relay.test";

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
    pub client: MoQSettings,
    pub server: MoQSettings,
    pub client_transport: fn() -> TransportConfig,
    pub server_transport: fn() -> TransportConfig,
    /// What the client wants the certificate to be for.
    pub server_name: &'static str,
}

impl Options {
    pub fn new(version: Version) -> Self {
        Self {
            seed: 1,
            client_versions: vec![version],
            server_versions: Version::ALL.to_vec(),
            up: Link::default(),
            down: Link::default(),
            client: MoQSettings::default(),
            server: MoQSettings::default(),
            client_transport: transport_config,
            server_transport: transport_config,
            server_name: NAME,
        }
    }
}

/// Something for one of the applications.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Output {
    Client(Event),
    ClientData(TrackData),
    Server(SessionId, Event),
    ServerData(SessionId, TrackData),
    /// `wake_at` has set it.
    Wake,
}

pub struct Simulation {
    pub start: Instant,
    pub now: Instant,
    pub client: MoQClient<QuinnTransport>,
    pub server: MoQServer<QuinnTransport>,
    pub up: Pipe,
    pub down: Pipe,
    /// The applications do not take data now.
    pub client_reads: bool,
    wakes: BTreeSet<Instant>,
}

impl Simulation {
    pub fn new(options: &Options) -> Self {
        let mut rng = Rng(options.seed);
        let start = Instant::now(); // Only the time since then is used.
        let mut endpoint_config = || {
            let mut config = EndpointConfig::default();
            let key = rng.next();
            config
                .rng_seed(Some(rng.seed()))
                .cid_generator(move || Box::new(HashedConnectionIdGenerator::from_key(key)));
            (Arc::new(config), Some(rng.seed()))
        };
        let (client_endpoint, client_seed) = endpoint_config();
        let (server_endpoint, server_seed) = endpoint_config();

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
        let endpoint = Endpoint::new(server_endpoint, Some(Arc::new(quic)), true, server_seed);
        let adapter = QuinnTransport::new(start, endpoint, None);
        let server = MoQServer::new(start, adapter, Setup::default(), options.server).unwrap();

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic =
            client_config(tls, &options.client_versions, (options.client_transport)()).unwrap();
        let endpoint = Endpoint::new(client_endpoint, None, true, client_seed);
        let adapter = QuinnTransport::new(start, endpoint, Some(quic));
        let remote: SocketAddr = SERVER.parse().unwrap();
        let client = MoQClient::new(
            start,
            adapter,
            remote,
            options.server_name,
            Setup::default(),
            options.client,
        );
        Self {
            start,
            now: start,
            client: client.unwrap(),
            server,
            up: Pipe::new(start, options.up, Rng(rng.next())),
            down: Pipe::new(start, options.down, Rng(rng.next())),
            client_reads: true,
            wakes: BTreeSet::new(),
        }
    }

    pub fn wake_at(&mut self, at: Instant) {
        self.wakes.insert(at);
    }

    pub fn client_command(&mut self, command: Command) -> Result<(), Error> {
        self.client.handle_event(Timed::new(self.now, command))
    }

    pub fn server_command(&mut self, id: SessionId, command: Command) -> Result<(), Error> {
        self.server
            .handle_event(Timed::new(self.now, (id, command)))
    }

    pub fn client_write(&mut self, data: TrackData) -> Result<(), Error> {
        self.client.handle_write(Timed::new(self.now, data))
    }

    pub fn server_write(&mut self, id: SessionId, data: TrackData) -> Result<(), Error> {
        self.server.handle_write(Timed::new(self.now, (id, data)))
    }

    /// Runs until an application has something to do, but not longer than `until`.
    pub fn next(&mut self, until: Instant) -> Option<Output> {
        let mut steps_at_this_time = 0;
        loop {
            while let Some(packet) = self.client.poll_write() {
                let mut packet = packet.message;
                assert_eq!(packet.remote, SERVER.parse().unwrap());
                packet.remote = CLIENT.parse().unwrap();
                self.up.send(self.now, packet);
            }
            while let Some(packet) = self.server.poll_write() {
                let mut packet = packet.message;
                assert_eq!(packet.remote, CLIENT.parse().unwrap());
                packet.remote = SERVER.parse().unwrap();
                self.down.send(self.now, packet);
            }
            if let Some(output) = self.poll_output() {
                return Some(output);
            }

            let next = [
                self.up.next_arrival(),
                self.down.next_arrival(),
                self.client.poll_timeout(),
                self.server.poll_timeout(),
                self.wakes.first().copied(),
            ];
            let next = next.into_iter().flatten().min();
            let Some(next) = next.filter(|next| *next <= until) else {
                self.now = until;
                return None;
            };
            if next > self.now {
                steps_at_this_time = 0;
                self.now = next;
            }
            steps_at_this_time += 1;
            assert!(steps_at_this_time < 10_000, "the time stands still");

            if let Some(packet) = self.up.receive(self.now) {
                self.server
                    .handle_read(Timed::new(self.now, packet))
                    .unwrap();
            }
            if let Some(packet) = self.down.receive(self.now) {
                self.client
                    .handle_read(Timed::new(self.now, packet))
                    .unwrap();
            }
            if self.client.poll_timeout().is_some_and(|at| at <= self.now) {
                self.client.handle_timeout(self.now).unwrap();
            }
            if self.server.poll_timeout().is_some_and(|at| at <= self.now) {
                self.server.handle_timeout(self.now).unwrap();
            }
            if self.wakes.first().is_some_and(|at| *at <= self.now) {
                self.wakes.pop_first();
                return Some(Output::Wake);
            }
        }
    }

    fn poll_output(&mut self) -> Option<Output> {
        if let Some(event) = self.client.poll_event() {
            return Some(Output::Client(event.message));
        }
        if let Some(event) = self.server.poll_event() {
            let (session_id, event) = event.message;
            return Some(Output::Server(session_id, event));
        }
        if self.client_reads
            && let Some(data) = self.client.poll_read()
        {
            return Some(Output::ClientData(data.message));
        }
        let data = self.server.poll_read()?;
        let (session_id, data) = data.message;
        Some(Output::ServerData(session_id, data))
    }

    pub fn connect(&mut self) -> SessionId {
        let (mut client, mut server) = (false, None);
        while !client || server.is_none() {
            match self.next(self.start + Duration::from_secs(60)) {
                Some(Output::Client(Event::Setup(_))) => client = true,
                Some(Output::Server(session_id, Event::Setup(_))) => server = Some(session_id),
                Some(other) => panic!("expected the setup, not {other:?}"),
                None => panic!("no connection within a minute"),
            }
        }
        server.unwrap()
    }
}
