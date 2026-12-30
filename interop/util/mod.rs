//! What the interop tests share. The other implementation is a program that a test
//! starts, a `Peer`. Our side is a session of `moqt` in the test itself, so the test sees
//! every object. `RelayServer` is our relay, between programs of the peer.

#![allow(dead_code, unused_imports)] // No test program needs everything.

/// The example, with our own `Chat` and the forwarder that serves it.
#[path = "../../examples/examples/chat/chat.rs"]
pub mod chat;
mod filters;
mod namespaces;
mod peer;
#[path = "../../examples/examples/util/relay.rs"]
mod relay;
mod relay_server;
#[path = "../../examples/examples/util/mod.rs"]
mod sessions;
mod track;
mod transport;

use std::future::poll_fn;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moqt::proto::Version;
use moqt::{Config, MoQSession, Request, Transport};

use chat::forwarder::Forwarder;

pub use filters::{Filtered, ensure_no_filters_go_to, fetch_filtered, subscribe_filtered};
pub use namespaces::Namespaces;
pub use peer::Peer;
pub use relay_server::RelayServer;
pub use track::{
    Mode, Object, Published, Receiver, fetch_all, fetchable, forward, many_streams, publish,
    publish_and_pause, publish_some, publish_to, serve_fetch, test_track, track_name, write_range,
};
pub use transport::IS_WEB_TRANSPORT;

/// Nothing here takes longer, unless it hangs.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Fails if the test hangs.
pub async fn in_time<T>(test: impl Future<Output = Result<T>>) -> Result<T> {
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::time::timeout(TIMEOUT, test)
        .await
        .context("it hangs")?
}

/// The programs of a peer: the folder in the variable `variable`, or where its
/// `build.sh` puts them.
pub fn programs(variable: &str, folder: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../target/interop")
                .join(folder)
        },
        PathBuf::from,
    )
}

/// As a peer takes it: "18".
pub fn draft(version: Version) -> &'static str {
    match version {
        Version::Draft18 => "18",
        _ => "22",
    }
}

/// The same for several, the best one first: "22,18". Each one gets `prefix`.
pub fn drafts(prefix: &str, versions: &[Version]) -> String {
    let names = versions
        .iter()
        .map(|version| format!("{prefix}{}", draft(*version)));
    names.collect::<Vec<_>>().join(",")
}

/// The ports of this test program. Others may run at the same time.
struct Ports {
    /// One for each block of ports that we have. Nobody else can bind it.
    guards: Vec<UdpSocket>,
    next: u16,
    end: u16,
}

/// A port for a peer that cannot say which one it has got. The system gives none of these to
/// whoever asks for any port, and other test programs have other blocks, so nobody takes it before
/// the peer does.
pub fn free_port() -> Result<u16> {
    const BLOCK: u16 = 100;
    static PORTS: Mutex<Ports> = Mutex::new(Ports {
        guards: Vec::new(),
        next: 0,
        end: 0,
    });
    let bind = |port: u16| UdpSocket::bind(("127.0.0.1", port));
    let mut ports = PORTS.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        while ports.next < ports.end {
            let port = ports.next;
            ports.next += 1;
            if bind(port).is_ok() {
                return Ok(port);
            }
        }
        let mut blocks = (20_000..30_000).step_by(usize::from(BLOCK));
        let block = blocks.find_map(|first| Some((first, bind(first).ok()?)));
        let (first, guard) = block.context("no free port")?;
        ports.guards.push(guard);
        (ports.next, ports.end) = (first + 1, first + BLOCK);
    }
}

/// A certificate and its key, as PEM files. They go when this is dropped.
#[derive(Debug)]
#[non_exhaustive]
pub struct Certificate {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Certificate {
    pub fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".into(), "localhost".into()])?;
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("moq-interop-{}-{next}", std::process::id());
        let folder = std::env::temp_dir();
        let cert = folder.join(format!("{name}.cert.pem"));
        let key = folder.join(format!("{name}.key.pem"));
        std::fs::write(&cert, made.cert.pem())?;
        std::fs::write(&key, made.signing_key.serialize_pem())?;
        Ok(Self { cert, key })
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cert);
        let _ = std::fs::remove_file(&self.key);
    }
}

/// Our side, when the peer connects to us.
#[derive(Debug)]
pub struct Server {
    transport: Box<dyn Transport>,
}

impl Server {
    /// It listens when this returns.
    pub fn new(versions: &[Version]) -> Result<Self> {
        let transport = transport::listen(&Certificate::new()?, versions)?;
        Ok(Self { transport })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.transport.local_addr()?.port())
    }

    pub async fn accept(&self) -> Result<MoQSession> {
        let connection = poll_fn(|cx| self.transport.poll_accept(cx)).await;
        let connection = connection.context("no connection")?;
        let session = MoQSession::accept(sessions::runtime()?, connection, Config::default());
        Ok(session.await?)
    }
}

/// The next request has to be a SUBSCRIBE for the track of the forwarder. It is served until its
/// session ends.
pub async fn serve_next(forwarder: &Forwarder, session: MoQSession) -> Result<()> {
    let request = session.next_request().await?;
    let Some(Request::Subscribe(request)) = request else {
        anyhow::bail!("not a SUBSCRIBE: {request:?}");
    };
    ensure!(request.full_track_name == track_name());
    let forwarder = forwarder.clone();
    tokio::spawn(async move {
        let result = forwarder.serve(request).await;
        log::info!("a subscriber has ended: {result:?}");
        // Until everything has arrived.
        while let Ok(Some(_)) = session.next_request().await {}
    });
    Ok(())
}

/// For a session that has a track which nobody reads: soon there is no room for it.
pub fn little_room() -> Config {
    let mut config = Config::default();
    config.settings.buffering_thresholds.per_session_receive = 256 << 10;
    config.subscription_receive = 64 << 10;
    config
}

/// Our side, when the peer is the server. It may still be starting: QUIC tries again.
pub async fn connect(
    port: u16,
    path: &str,
    certificate: &Certificate,
    versions: &[Version],
) -> Result<MoQSession> {
    connect_with(port, path, certificate, versions, Config::default()).await
}

pub async fn connect_with(
    port: u16,
    path: &str,
    certificate: &Certificate,
    versions: &[Version],
    config: Config,
) -> Result<MoQSession> {
    let transport = transport::client(certificate, versions)?;
    let (runtime, addr) = (sessions::runtime()?, ([127, 0, 0, 1], port).into());
    let uri = format!("moqt://localhost:{port}{path}");
    let session = MoQSession::connect(runtime, &*transport, addr, &uri, config);
    Ok(session.await?)
}
