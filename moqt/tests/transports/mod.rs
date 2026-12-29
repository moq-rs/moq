//! Clients and servers on real sockets, with every transport that is there. They know each
//! other.

use std::sync::Arc;

use moqt::proto::Version;
#[cfg(feature = "transport-quiche")]
use moqt::transport::quic::quiche::{self, QuicheTransport};
use moqt::transport::quic::quinn::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer,
};
use moqt::transport::quic::quinn::{self, QuinnTransport, rustls, transport_config};
use moqt::{Runtime, Transport};

pub const LOCALHOST: &str = "127.0.0.1:0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Quinn,
    #[cfg(feature = "transport-quiche")]
    Quiche,
}

pub struct Certificate {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    #[cfg(feature = "transport-quiche")]
    files: Files,
}

/// The same for `quiche`, which only takes files. They go when this is dropped.
#[cfg(feature = "transport-quiche")]
struct Files {
    cert: String,
    key: String,
}

#[cfg(feature = "transport-quiche")]
impl Files {
    fn new(made: &rcgen::CertifiedKey<rcgen::KeyPair>) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (id, next) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let write = |kind, contents: String| {
            let folder = env!("CARGO_TARGET_TMPDIR");
            let path = format!("{folder}/moqt-{id}-{next}.{kind}.pem");
            std::fs::write(&path, contents).unwrap();
            path
        };
        Self {
            cert: write("cert", made.cert.pem()),
            key: write("key", made.signing_key.serialize_pem()),
        }
    }
}

#[cfg(feature = "transport-quiche")]
impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cert);
        let _ = std::fs::remove_file(&self.key);
    }
}

impl Certificate {
    pub fn new() -> Self {
        Self::of(&["localhost", "127.0.0.1"])
    }

    pub fn of(hosts: &[&str]) -> Self {
        let hosts: Vec<_> = hosts.iter().map(ToString::to_string).collect();
        let made = rcgen::generate_simple_self_signed(hosts).unwrap();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        Self {
            #[cfg(feature = "transport-quiche")]
            files: Files::new(&made),
            certificate: made.cert.into(),
            key: key.into(),
        }
    }

    pub fn server(&self, kind: Kind, runtime: Arc<dyn Runtime>) -> Arc<dyn Transport> {
        let local = LOCALHOST.parse().unwrap();
        match kind {
            Kind::Quinn => {
                let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
                let tls = rustls::ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
                    .unwrap();
                let quic = quinn::server_config(tls, Version::ALL, transport_config()).unwrap();
                Arc::new(QuinnTransport::server(runtime, local, quic).unwrap())
            }
            #[cfg(feature = "transport-quiche")]
            Kind::Quiche => {
                let mut quic = quiche::server_config(Version::ALL).unwrap();
                quic.load_cert_chain_from_pem_file(&self.files.cert)
                    .unwrap();
                quic.load_priv_key_from_pem_file(&self.files.key).unwrap();
                Arc::new(QuicheTransport::server(runtime, local, quic).unwrap())
            }
        }
    }

    pub fn client(
        &self,
        kind: Kind,
        runtime: Arc<dyn Runtime>,
        version: Version,
    ) -> Arc<dyn Transport> {
        let local = LOCALHOST.parse().unwrap();
        match kind {
            Kind::Quinn => {
                let mut roots = rustls::RootCertStore::empty();
                roots.add(self.certificate.clone()).unwrap();
                let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
                let tls = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                let quic = quinn::client_config(tls, &[version], transport_config()).unwrap();
                Arc::new(QuinnTransport::client(runtime, local, quic).unwrap())
            }
            #[cfg(feature = "transport-quiche")]
            Kind::Quiche => {
                let mut quic = quiche::client_config(&[version]).unwrap();
                quic.load_verify_locations_from_file(&self.files.cert)
                    .unwrap();
                Arc::new(QuicheTransport::client(runtime, local, quic).unwrap())
            }
        }
    }
}
