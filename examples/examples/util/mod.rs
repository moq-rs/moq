//! What the examples share: certificates, URLs and versions.

#![allow(dead_code)] // No example needs everything.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use moqt::proto::{Setup, Version};
use moqt::transport::quinn::rustls::pki_types::pem::PemObject;
use moqt::transport::quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use moqt::transport::quinn::rustls::{self, RootCertStore};
use moqt::transport::quinn::{QuinnTransport, client_config, transport_config};
use moqt::{MoQClient, Runtime, UdpHandle, default_runtime};

/// A `clap` parser: "18,22".
pub fn parse_versions(text: &str) -> Result<Version> {
    match text {
        "18" => Ok(Version::Draft18),
        "22" => Ok(Version::Draft22),
        _ => bail!("the versions are 18 and 22"),
    }
}

/// `moqt://host:port/path`: MOQT directly over QUIC.
#[derive(Debug, Clone)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl std::str::FromStr for Url {
    type Err = anyhow::Error;

    fn from_str(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("moqt://")
            .context("the URL has to begin with moqt://")?;
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, "/"),
        };
        let (host, port) = authority.rsplit_once(':').context("no port in the URL")?;
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(),
            port: port.parse().context("the port in the URL")?,
            path: path.to_owned(),
        })
    }
}

impl Url {
    /// SETUP of a client says where it wants to go (9.3.1).
    pub fn setup(&self) -> Setup {
        let mut setup = Setup::default();
        setup.path = Some(self.path.clone());
        setup.authority = Some(format!("{}:{}", self.host, self.port));
        setup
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

pub fn server_tls(cert: &Path, key: &Path) -> Result<rustls::ServerConfig> {
    let private_key = PrivateKeyDer::from_pem_file(key);
    let private_key = private_key.with_context(|| format!("the key in {}", key.display()))?;
    let tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certificates(cert)?, private_key)?;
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

/// The one that the features of `moqt` have added.
pub fn runtime() -> Result<Arc<dyn Runtime>> {
    default_runtime().context("moqt was built without a runtime")
}

/// Begins to connect. The first event is `Event::Setup`.
pub async fn connect(
    url: &Url,
    ca: &Path,
    versions: &[Version],
) -> Result<UdpHandle<MoQClient<QuinnTransport>>> {
    let mut addresses = tokio::net::lookup_host((url.host.as_str(), url.port)).await?;
    let remote: SocketAddr = addresses.next().context("the host has no address")?;
    let quic = client_config(client_tls(ca)?, versions, transport_config())?;
    let settings = moqt::proto::MoQSettings::default();
    let now = Instant::now();
    let client = MoQClient::new(
        now,
        QuinnTransport::client(now, quic),
        remote,
        &url.host,
        url.setup(),
        settings,
    )?;
    Ok(UdpHandle::connect_to(runtime()?, remote, client)?)
}
