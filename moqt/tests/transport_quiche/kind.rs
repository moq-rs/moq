//! What the tests of native QUIC and of WebTransport on `quiche` do not share.

use std::error::Error as _;
use std::sync::Arc;

use moqt::proto::Version;
use moqt::transport::quic::quiche::quiche::{self, Config};
use moqt::transport::quic::quiche::{ConnectionError, QuicheTransport};
pub use moqt::transport::quic::quiche::{client_config, server_config};
use moqt::{Error, Runtime};

pub type Kind = QuicheTransport;

/// What the server gets if the URI has no path.
pub const NO_PATH: &str = "";
/// If both sides know several versions, `quiche` takes the first one of the client.
pub const SERVER_CHOOSES_VERSION: bool = false;

pub fn kind(_: Arc<dyn Runtime>, quic: QuicheTransport, _: &[Version]) -> Kind {
    quic
}

pub fn few_streams(config: &mut Config) {
    // One is the control stream.
    config.set_initial_max_streams_uni(3);
}

/// Why QUIC has given up.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    NoCommonVersion,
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
    match source.downcast_ref().unwrap() {
        ConnectionError::ClosedByPeer {
            is_app: false,
            code: 2,
            ..
        } => Reason::Refused,
        // The server has not found one, and that ends the handshake.
        ConnectionError::NoCommonVersion => Reason::NoCommonVersion,
        ConnectionError::TimedOut => Reason::TimedOut,
        _ => Reason::Other,
    }
}
