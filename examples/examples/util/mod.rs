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
use moqt::transport::web_transport::quinn::{self as web_transport, QuinnWebTransport};
use moqt::{Config, MoQSession, MoQUri, Runtime, Transport, default_runtime};
use tokio::time::timeout;

/// A `clap` parser: "18,22".
pub fn parse_versions(text: &str) -> Result<Version> {
    match text {
        "18" => Ok(Version::Draft18),
        "22" => Ok(Version::Draft22),
        _ => bail!("the versions are 18 and 22"),
    }
}

/// Where a server is, and how to talk to it.
#[derive(Debug, Clone)]
pub struct Url {
    /// `moqt` has only one kind of URI. The transport decides.
    pub(super) uri: MoQUri,
    pub is_web_transport: bool,
}

/// A `clap` parser: `moqt://` for QUIC, and `https://` for WebTransport.
pub fn parse_url(text: &str) -> Result<Url> {
    let (scheme, rest) = text.split_once("://").unwrap_or_default();
    let is_web_transport = scheme.eq_ignore_ascii_case("https");
    if !is_web_transport && !scheme.eq_ignore_ascii_case("moqt") {
        bail!("it has to begin with moqt:// or https://");
    }
    let uri = format!("moqt://{rest}").parse()?;
    Ok(Url {
        uri,
        is_web_transport,
    })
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
pub async fn connect(url: &Url, ca: &Path, versions: &[Version]) -> Result<MoQSession> {
    connect_with(url, client_tls(ca)?, versions, LIMIT, |_| {}).await
}

/// Configure each address attempt independently, for example to record its initial CID.
pub async fn connect_with(
    url: &Url,
    tls: rustls::ClientConfig,
    versions: &[Version],
    limit: Duration,
    mut configure: impl FnMut(&mut ClientConfig),
) -> Result<MoQSession> {
    let uri = &url.uri;
    let quic = match url.is_web_transport {
        true => web_transport::client_config(tls, transport_config())?,
        false => client_config(tls, versions, transport_config())?,
    };
    let mut result = Err(anyhow!("the host has no address"));
    let mut addresses = tokio::net::lookup_host((uri.host(), uri.port()))
        .await?
        .peekable();
    while let Some(addr) = addresses.next() {
        // There is no reason to cut short the last attempt for a fallback.
        let limit = if addresses.peek().is_some() {
            limit
        } else {
            LIMIT
        };
        let mut attempt = quic.clone();
        configure(&mut attempt);
        let session = timeout(limit, connect_to(addr, url, versions, attempt)).await;
        result = session.unwrap_or_else(|_| Err(anyhow!("{addr} does not answer")));
        match &result {
            Ok(_) => break,
            Err(error) => log::debug!("{addr}: {error}"),
        }
    }
    let session = result?;
    let (version, setup) = (session.version(), session.peer_setup());
    let transport = match url.is_web_transport {
        true => "WebTransport",
        false => "QUIC",
    };
    log::info!("connected with {version:?} over {transport}: {setup:?}");
    Ok(session)
}

async fn connect_to(
    addr: SocketAddr,
    url: &Url,
    versions: &[Version],
    quic: ClientConfig,
) -> Result<MoQSession> {
    // Not every system has sockets that can do both.
    let local: IpAddr = match addr {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let runtime = runtime()?;
    let (local, config) = ((local, 0).into(), Config::default());
    let transport: Box<dyn Transport> = match url.is_web_transport {
        true => {
            let transport = QuinnWebTransport::client(runtime.clone(), local, quic, versions)?;
            Box::new(transport)
        }
        false => Box::new(QuinnTransport::client(runtime.clone(), local, quic)?),
    };
    let uri = url.uri.to_string();
    Ok(MoQSession::connect(runtime, &*transport, addr, &uri, config).await?)
}
