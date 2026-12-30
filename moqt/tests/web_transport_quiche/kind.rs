//! What the tests of native QUIC and of WebTransport on `quiche` do not share.

use std::error::Error as _;
use std::sync::Arc;

use moqt::proto::Version;
use moqt::transport::quic::quiche::quiche::{self, Config};
use moqt::transport::quic::quiche::{self as native, ConnectionError, QuicheTransport};
use moqt::transport::web_transport::WebTransportError;
use moqt::transport::web_transport::quiche::{self as web, QuicheWebTransport};
use moqt::{Error, Runtime};

use crate::simulation::{Certificate, Options, Simulation};

pub use web::server_config;

pub type Kind = QuicheWebTransport;

/// What the server gets if the URI has no path: that is how HTTP has it.
pub const NO_PATH: &str = "/";
/// The version is not chosen by ALPN.
pub const SERVER_CHOOSES_VERSION: bool = true;

pub fn client_config(_: &[Version]) -> quiche::Result<Config> {
    web::client_config()
}

pub fn kind(runtime: Arc<dyn Runtime>, quic: QuicheTransport, versions: &[Version]) -> Kind {
    QuicheWebTransport::new(runtime, quic, versions)
}

/// What the client's QUIC opens from now on is native.
pub fn use_native_client(simulation: &Simulation, version: Version) {
    let mut config = native::client_config(&[version]).unwrap();
    Certificate::new().trust(&mut config);
    simulation.client.quic().set_client_config(config);
}

/// The server does not know `h3`.
pub fn only_native_server() -> Simulation {
    let mut options = Options::new(Version::Draft22);
    options.server_transport = |config| native::configure(config, Version::ALL).unwrap();
    Simulation::new(&options)
}

pub fn few_streams(config: &mut Config) {
    // One is the control stream, and one is that of HTTP/3.
    config.set_initial_max_streams_uni(4);
}

/// Why there is no connection.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    NoCommonVersion,
    /// The server does not know `h3`.
    NoHttp,
    Refused,
    WrongCertificate,
    TimedOut,
    SocketFailed,
    Other,
}

pub fn reason(error: &Error) -> Reason {
    let Error::Transport(error) = error else {
        panic!("{error:?}");
    };
    let source = error.source().unwrap();
    if source.is::<std::io::Error>() {
        return Reason::SocketFailed;
    }
    if let Some(error) = source.downcast_ref::<quiche::Error>() {
        return match error {
            quiche::Error::TlsFail => Reason::WrongCertificate,
            _ => Reason::Other,
        };
    }
    if let Some(WebTransportError::Rejected { status: 400 }) = source.downcast_ref() {
        return Reason::NoCommonVersion;
    }
    match source.downcast_ref().unwrap() {
        ConnectionError::ClosedByPeer {
            is_app: false,
            code: 2,
            ..
        } => Reason::Refused,
        // Of ALPN, not of WebTransport.
        ConnectionError::NoCommonVersion => Reason::NoHttp,
        ConnectionError::TimedOut => Reason::TimedOut,
        _ => Reason::Other,
    }
}
