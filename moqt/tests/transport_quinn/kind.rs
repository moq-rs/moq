//! What the tests of native QUIC and of WebTransport on `quinn` do not share.

use std::error::Error as _;
use std::sync::Arc;
use std::task::{Context, Poll};

use moqt::proto::Version;
use moqt::transport::quic::quinn::quinn::{self, ConnectionError, TransportConfig};
use moqt::transport::quic::quinn::{QuinnConnection, QuinnTransport, transport_config};
pub use moqt::transport::quic::quinn::{client_config, server_config};
use moqt::{Error, Runtime};

pub type Kind = QuinnTransport;
pub type Accepted = QuinnConnection;

/// What the server gets if the URI has no path.
pub const NO_PATH: &str = "";

pub fn kind(_: Arc<dyn Runtime>, quic: QuinnTransport, _: &[Version]) -> Kind {
    quic
}

pub fn poll_incoming(server: &Kind, cx: &mut Context<'_>) -> Poll<Option<Accepted>> {
    server.poll_incoming(cx)
}

pub fn quinn(connection: &Accepted) -> Option<&quinn::Connection> {
    connection.quinn()
}

pub fn few_streams() -> TransportConfig {
    let mut config = transport_config();
    // One is the control stream.
    config.max_concurrent_uni_streams(3_u8.into());
    config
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
    reason_of_quic(error.source().unwrap().downcast_ref().unwrap())
}

fn reason_of_quic(error: &ConnectionError) -> Reason {
    match error {
        ConnectionError::ConnectionClosed(close) => match u64::from(close.error_code) {
            2 => Reason::Refused,
            0x178 => Reason::NoCommonVersion,
            _ => Reason::Other,
        },
        ConnectionError::TransportError(error) if u64::from(error.code) >= 0x100 => {
            Reason::WrongCertificate
        }
        // `quinn` only logs what the socket says.
        ConnectionError::TransportError(_) => Reason::SocketFailed,
        ConnectionError::TimedOut => Reason::TimedOut,
        _ => Reason::Other,
    }
}
