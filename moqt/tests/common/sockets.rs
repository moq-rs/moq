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
#[cfg(feature = "web-transport-quiche")]
use moqt::transport::web_transport::quiche::{self as web_quiche, QuicheWebTransport};
#[cfg(feature = "web-transport-quinn")]
use moqt::transport::web_transport::quinn::{self as web_quinn, QuinnWebTransport};
use moqt::{Runtime, Transport};

pub const LOCALHOST: &str = "127.0.0.1:0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Quinn,
    #[cfg(feature = "transport-quiche")]
    Quiche,
    /// WebTransport. The server also takes native QUIC.
    #[cfg(feature = "web-transport-quinn")]
    QuinnWeb,
    #[cfg(feature = "web-transport-quiche")]
    QuicheWeb,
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

    pub fn server_tls(&self) -> rustls::ServerConfig {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
            .unwrap()
    }

    pub fn client_tls(&self) -> rustls::ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.certificate.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth()
    }

    #[cfg(feature = "transport-quiche")]
    fn identify(&self, quic: &mut quiche::quiche::Config) {
        quic.load_cert_chain_from_pem_file(&self.files.cert)
            .unwrap();
        quic.load_priv_key_from_pem_file(&self.files.key).unwrap();
    }

    /// It has all versions.
    #[allow(dead_code)]
    pub fn server(&self, kind: Kind, runtime: Arc<dyn Runtime>) -> Arc<dyn Transport> {
        self.server_with(kind, runtime, Version::ALL)
    }

    pub fn server_with(
        &self,
        kind: Kind,
        runtime: Arc<dyn Runtime>,
        versions: &[Version],
    ) -> Arc<dyn Transport> {
        let local = LOCALHOST.parse().unwrap();
        match kind {
            Kind::Quinn => {
                let tls = self.server_tls();
                let quic = quinn::server_config(tls, versions, transport_config()).unwrap();
                Arc::new(QuinnTransport::server(runtime, local, quic).unwrap())
            }
            #[cfg(feature = "web-transport-quinn")]
            Kind::QuinnWeb => {
                let tls = self.server_tls();
                let quic = web_quinn::server_config(tls, versions, transport_config()).unwrap();
                let server = QuinnWebTransport::server(runtime, local, quic, versions);
                Arc::new(server.unwrap())
            }
            #[cfg(feature = "web-transport-quiche")]
            Kind::QuicheWeb => {
                let mut quic = web_quiche::server_config(versions).unwrap();
                self.identify(&mut quic);
                let server = QuicheWebTransport::server(runtime, local, quic, versions);
                Arc::new(server.unwrap())
            }
            #[cfg(feature = "transport-quiche")]
            Kind::Quiche => {
                let mut quic = quiche::server_config(versions).unwrap();
                self.identify(&mut quic);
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
                let tls = self.client_tls();
                let quic = quinn::client_config(tls, &[version], transport_config()).unwrap();
                Arc::new(QuinnTransport::client(runtime, local, quic).unwrap())
            }
            #[cfg(feature = "web-transport-quinn")]
            Kind::QuinnWeb => {
                let quic = web_quinn::client_config(self.client_tls(), transport_config());
                let quic = quic.unwrap();
                let client = QuinnWebTransport::client(runtime, local, quic, &[version]);
                Arc::new(client.unwrap())
            }
            #[cfg(feature = "web-transport-quiche")]
            Kind::QuicheWeb => {
                let mut quic = web_quiche::client_config().unwrap();
                quic.load_verify_locations_from_file(&self.files.cert)
                    .unwrap();
                let client = QuicheWebTransport::client(runtime, local, quic, &[version]);
                Arc::new(client.unwrap())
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

/// Each test, with every transport on both sides.
#[allow(unused_macros)]
macro_rules! on_all_transports {
    ($($(#[$meta:meta])* $test:ident,)*) => {
        on_all_transports! {
            @ quinn (Quinn, Quinn) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "transport-quiche")]
        on_all_transports! {
            @ quiche (Quiche, Quiche) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "transport-quiche")]
        on_all_transports! {
            @ quiche_client (Quiche, Quinn) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "transport-quiche")]
        on_all_transports! {
            @ quiche_server (Quinn, Quiche) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "web-transport-quinn")]
        on_all_transports! {
            @ web_quinn (QuinnWeb, QuinnWeb) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "web-transport-quinn")]
        on_all_transports! {
            @ web_quinn_with_a_native_client (Quinn, QuinnWeb) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "web-transport-quiche")]
        on_all_transports! {
            @ web_quiche_with_a_native_client (Quiche, QuicheWeb) $($(#[$meta])* $test,)*
        }
        #[cfg(feature = "web-transport-quiche")]
        on_all_transports! {
            @ web_quiche (QuicheWeb, QuicheWeb) $($(#[$meta])* $test,)*
        }
        #[cfg(all(feature = "web-transport-quinn", feature = "web-transport-quiche"))]
        on_all_transports! {
            @ web_quiche_client (QuicheWeb, QuinnWeb) $($(#[$meta])* $test,)*
        }
        #[cfg(all(feature = "web-transport-quinn", feature = "web-transport-quiche"))]
        on_all_transports! {
            @ web_quiche_server (QuinnWeb, QuicheWeb) $($(#[$meta])* $test,)*
        }
    };
    (@ $module:ident ($client:ident, $server:ident) $($(#[$meta:meta])* $test:ident,)*) => {
        mod $module {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
                $(#[$meta])*
                async fn $test() {
                    super::$test(super::Kind::$client, super::Kind::$server).await;
                }
            )*
        }
    };
}
