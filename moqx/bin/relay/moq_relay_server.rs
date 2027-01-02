//! A relay, as moxygen's `moqrelayserver` is one. Clients of both drafts can use it, and talk to
//! each other through it, over QUIC or over WebTransport, on the same port.
//!
//! Whoever wants to be found publishes his namespace or his tracks. The others can subscribe to
//! those, fetch them, and ask what there is.
//!
//! SIGUSR1 sends GOAWAY to all clients. Ctrl-C and SIGTERM, with which systemd and Docker stop a
//! program, close all sessions.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::pin;

use anyhow::{Context, Result, bail};
use clap::{ArgAction, Parser, ValueEnum};
use moqr::{CacheSettings, PublisherPolicy, RelaySettings};
use moqt::proto::Version;
use moqt::proto::code::SessionCloseErrorCode;
use moqt::proto::message::Goaway;
use moqt::proto::track::TrackNamespace;
use moqt::transport::quic::quinn::transport_config;
use moqt::transport::web_transport::quinn::{QuinnWebTransport, server_config};
use moqt::{Config, Connection, MoQTSession, Transport, mode};
use moqx::relay::Relay;
use moqx::util;
use tokio::task::JoinSet;

/// Who has a track that two clients publish
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Policy {
    /// The new one. A client that has lost its connection can return at once
    LastWins,
    /// The old one, until it has gone. Nobody can take its track away
    FirstWins,
}

#[derive(Parser)]
struct Args {
    /// The certificate, as PEM
    #[arg(long)]
    cert: PathBuf,
    /// The key, as PEM
    #[arg(long)]
    key: PathBuf,
    /// The path that clients have to ask for. With "/", a URI does not need a path
    #[arg(long, default_value = "/moq-relay")]
    endpoint: String,
    /// Where it listens
    #[arg(long, default_value = "[::]:9668")]
    listen: SocketAddr,
    /// Versions of the draft, the best one first
    #[arg(long, value_delimiter = ',', default_value = "22,18", value_parser = util::parse_versions)]
    versions: Vec<Version>,
    /// How many clients may be connected at the same time. The others are refused
    #[arg(long, default_value_t = 1024)]
    max_connections: usize,
    /// Only namespaces that begin with these fields: a/b/c
    #[arg(long, value_delimiter = '/')]
    allowed_ns: Vec<String>,
    /// Who has a track that two clients publish with PUBLISH
    #[arg(long, value_enum, default_value = "last-wins")]
    publisher_policy: Policy,
    /// Keep objects, for those who fetch them
    #[arg(long, default_value_t = true, action = ArgAction::Set)]
    enable_cache: bool,
    /// 0: no cache
    #[arg(long, default_value_t = 100)]
    max_cached_tracks: usize,
    /// Older groups go first
    #[arg(long, default_value_t = 3)]
    max_cached_groups_per_track: usize,
}

impl Args {
    fn settings(&self) -> RelaySettings {
        let cache = CacheSettings::default()
            .with_max_cached_tracks(self.max_cached_tracks)
            .with_max_cached_groups_per_track(self.max_cached_groups_per_track);
        let publisher_policy = match self.publisher_policy {
            Policy::LastWins => PublisherPolicy::LastWins,
            Policy::FirstWins => PublisherPolicy::FirstWins,
        };
        let mut settings = RelaySettings::default()
            .with_publisher_policy(publisher_policy)
            .with_allowed_namespace_prefix(TrackNamespace::new(self.allowed_ns.clone()));
        settings.cache = self.enable_cache.then_some(cache);
        settings
    }

    fn listen(&self) -> Result<QuinnWebTransport> {
        let tls = util::server_tls(&self.cert, &self.key)?;
        let quic = server_config(tls, &self.versions, transport_config())?;
        let runtime = util::runtime()?;
        let transport = QuinnWebTransport::server(runtime, self.listen, quic, &self.versions)?;
        transport.set_max_connections(self.max_connections);
        log::info!("listening on {}", transport.local_addr()?);
        Ok(transport)
    }
}

/// A URI without a path arrives as none, as an empty one or as "/": that depends on the client, and
/// on the transport.
fn or_root(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

/// Who it is, for the log. A client with IPv4 gets its usual address.
fn peer(connection: &dyn Connection) -> String {
    match connection.remote_addr() {
        Some(addr) => SocketAddr::new(addr.ip().to_canonical(), addr.port()).to_string(),
        None => "somebody".to_owned(),
    }
}

async fn serve_session(
    relay: Relay,
    endpoint: String,
    peer: String,
    connection: Box<dyn Connection>,
) -> Result<()> {
    let config = Config::default();
    let session = MoQTSession::<mode::Relay>::accept(util::runtime()?, connection, config).await?;
    let (version, setup) = (session.version(), session.peer_setup());
    log::info!("{peer}: a client with {version:?}: {setup:?}");
    let path = setup.path.clone();
    if or_root(path.as_deref().unwrap_or_default()) != or_root(&endpoint) {
        let code = SessionCloseErrorCode::INVALID_PATH;
        session.close_with(code, "no such endpoint").await;
        bail!("nothing is at {path:?}");
    }
    Ok(relay.run(session).await?)
}

/// SIGUSR1 and SIGTERM. Only Unix has them.
struct Signals {
    #[cfg(unix)]
    goaway: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> Result<Self> {
        #[cfg(unix)]
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            #[cfg(unix)]
            goaway: signal(SignalKind::user_defined1())?,
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// `true`: GOAWAY. `false`: the end.
    async fn recv(&mut self) -> bool {
        #[cfg(unix)]
        tokio::select! {
            Some(()) = self.goaway.recv() => return true,
            Some(()) = self.terminate.recv() => return false,
            else => {}
        }
        std::future::pending().await
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    let mut signals = Signals::new()?;
    let relay = Relay::new(util::runtime()?, args.settings());
    let transport = args.listen()?;
    let mut sessions = JoinSet::new();
    // A new one in each round would miss a signal between two rounds.
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            connection = transport.accept() => {
                let connection = connection.context("the socket has failed")?;
                let (relay, endpoint) = (relay.clone(), args.endpoint.clone());
                let peer = peer(&*connection);
                sessions.spawn(async move {
                    let result = serve_session(relay, endpoint, peer.clone(), connection).await;
                    log::info!("{peer}: a session has ended: {result:?}");
                });
            }
            Some(_) = sessions.join_next() => {}
            is_goaway = signals.recv() => {
                if !is_goaway {
                    break;
                }
                log::info!("GOAWAY to {} sessions", sessions.len());
                relay.goaway(&Goaway::default());
            }
            _ = &mut ctrl_c => break,
        }
    }
    transport.close();
    // Every client learns of the end.
    relay.close().await;
    sessions.shutdown().await;
    Ok(())
}
