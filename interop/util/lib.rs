//! What the interop tests share. The other implementation is a program that a test
//! starts, a `Peer`. Our side is a session of `moqt` in the test itself, so the test sees
//! every object.

mod peer;
#[path = "../../examples/examples/util/mod.rs"]
mod sessions;
mod track;

use std::future::poll_fn;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(feature = "transport-quiche")]
use moqt::MoQUri;
use moqt::proto::Version;
#[cfg(feature = "transport-quiche")]
use moqt::transport::quic::quiche::{QuicheTransport, client_config, server_config};
#[cfg(not(feature = "transport-quiche"))]
use moqt::transport::quic::quinn::{QuinnTransport, server_config, transport_config};
use moqt::{Config, MoQSession, Transport};

pub use peer::Peer;
pub use track::{Mode, Object, Published, Receiver, publish, test_track, track_name};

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

/// A port for a peer that cannot say which one it has got. The system gives none of these to
/// whoever asks for any port, so nobody takes it before the peer does.
pub fn free_port() -> Result<u16> {
    const FIRST: u32 = 20_000;
    const COUNT: u32 = 10_000;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // Test programs that run at once begin at different places.
    let begin = std::process::id().wrapping_mul(101) % COUNT;
    for _ in 0..COUNT {
        let next = u32::try_from(NEXT.fetch_add(1, Ordering::Relaxed))?;
        let port = u16::try_from(FIRST + (begin + next) % COUNT)?;
        if UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    anyhow::bail!("no port is free")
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

#[cfg(not(feature = "transport-quiche"))]
fn listen(certificate: &Certificate, version: Version) -> Result<Box<dyn Transport>> {
    let tls = sessions::server_tls(&certificate.cert, &certificate.key)?;
    let quic = server_config(tls, &[version], transport_config())?;
    let transport = QuinnTransport::server(sessions::runtime()?, "127.0.0.1:0".parse()?, quic)?;
    Ok(Box::new(transport))
}

#[cfg(feature = "transport-quiche")]
fn listen(certificate: &Certificate, version: Version) -> Result<Box<dyn Transport>> {
    let mut quic = server_config(&[version])?;
    quic.load_cert_chain_from_pem_file(&certificate.cert.to_string_lossy())?;
    quic.load_priv_key_from_pem_file(&certificate.key.to_string_lossy())?;
    let transport = QuicheTransport::server(sessions::runtime()?, "127.0.0.1:0".parse()?, quic)?;
    Ok(Box::new(transport))
}

/// Our side, when the peer connects to us.
#[derive(Debug)]
pub struct Server {
    transport: Box<dyn Transport>,
}

impl Server {
    /// It listens when this returns.
    pub fn new(version: Version) -> Result<Self> {
        let transport = listen(&Certificate::new()?, version)?;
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

/// Our side, when the peer is the server. It may still be starting: QUIC tries again.
pub async fn connect(
    port: u16,
    path: &str,
    certificate: &Certificate,
    version: Version,
) -> Result<MoQSession> {
    let uri = format!("moqt://127.0.0.1:{port}{path}");
    connect_to(&uri, certificate, version).await
}

#[cfg(not(feature = "transport-quiche"))]
async fn connect_to(uri: &str, certificate: &Certificate, version: Version) -> Result<MoQSession> {
    sessions::connect(&uri.parse()?, &certificate.cert, &[version]).await
}

#[cfg(feature = "transport-quiche")]
async fn connect_to(uri: &str, certificate: &Certificate, version: Version) -> Result<MoQSession> {
    let mut quic = client_config(&[version])?;
    quic.load_verify_locations_from_file(&certificate.cert.to_string_lossy())?;
    let runtime = sessions::runtime()?;
    let transport = QuicheTransport::client(runtime.clone(), "127.0.0.1:0".parse()?, quic)?;
    let remote: MoQUri = uri.parse()?;
    let remote = format!("{}:{}", remote.host(), remote.port()).parse()?;
    Ok(MoQSession::connect(runtime, &transport, remote, uri, Config::default()).await?)
}
