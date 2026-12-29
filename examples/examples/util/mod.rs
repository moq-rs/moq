//! What the examples share: certificates, versions and the way to a server.

#![allow(dead_code)] // No example needs everything.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use moqt::proto::Version;
use moqt::transport::quic::quinn::quinn::ClientConfig;
use moqt::transport::quic::quinn::rustls::pki_types::pem::PemObject;
use moqt::transport::quic::quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use moqt::transport::quic::quinn::rustls::{self, RootCertStore};
use moqt::transport::quic::quinn::{QuinnTransport, client_config, transport_config};
use moqt::{Config, MoQSession, MoQUri, Runtime, default_runtime};
use tokio::time::timeout;

/// A `clap` parser: "18,22".
pub fn parse_versions(text: &str) -> Result<Version> {
    match text {
        "18" => Ok(Version::Draft18),
        "22" => Ok(Version::Draft22),
        _ => bail!("the versions are 18 and 22"),
    }
}

fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certificates = CertificateDer::pem_file_iter(path);
    let certificates = certificates.and_then(Iterator::collect::<Result<Vec<_>, _>>);
    certificates.with_context(|| format!("the certificates in {}", path.display()))
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn certificate(
    cert: &Path,
    key: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let private_key = PrivateKeyDer::from_pem_file(key);
    let private_key = private_key.with_context(|| format!("the key in {}", key.display()))?;
    Ok((certificates(cert)?, private_key))
}

pub fn server_tls(cert: &Path, key: &Path) -> Result<rustls::ServerConfig> {
    let (chain, private_key) = certificate(cert, key)?;
    let tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, private_key)?;
    Ok(tls)
}

/// Trusts what is in the file `ca`, and nothing else.
pub fn client_tls(ca: &Path) -> Result<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(ca)? {
        roots.add(certificate)?;
    }
    let tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tls)
}

/// The one that this task runs on.
pub fn runtime() -> Result<Arc<dyn Runtime>> {
    default_runtime().context("this is not a task of a runtime that moqt was built with")
}

/// If a host has several addresses, each has this much time.
const LIMIT: Duration = Duration::from_secs(5);

/// Returns when the server has answered. The session keeps what it needs of the transport.
pub async fn connect(uri: &MoQUri, ca: &Path, versions: &[Version]) -> Result<MoQSession> {
    let quic = client_config(client_tls(ca)?, versions, transport_config())?;
    let mut result = Err(anyhow!("the host has no address"));
    for addr in tokio::net::lookup_host((uri.host(), uri.port())).await? {
        let session = timeout(LIMIT, connect_to(addr, uri, quic.clone())).await;
        result = session.unwrap_or_else(|_| Err(anyhow!("{addr} does not answer")));
        match &result {
            Ok(_) => break,
            Err(error) => log::debug!("{addr}: {error}"),
        }
    }
    let session = result?;
    let (version, setup) = (session.version(), session.peer_setup());
    log::info!("connected with {version:?}: {setup:?}");
    Ok(session)
}

async fn connect_to(addr: SocketAddr, uri: &MoQUri, quic: ClientConfig) -> Result<MoQSession> {
    // Not every system has sockets that can do both.
    let local: IpAddr = match addr {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let runtime = runtime()?;
    let transport = QuinnTransport::client(runtime.clone(), (local, 0).into(), quic)?;
    let (uri, config) = (uri.to_string(), Config::default());
    Ok(MoQSession::connect(runtime, &transport, addr, &uri, config).await?)
}
