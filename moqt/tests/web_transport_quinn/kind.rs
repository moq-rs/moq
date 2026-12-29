//! What the tests of native QUIC and of WebTransport on `quinn` do not share.

use std::error::Error as StdError;
use std::sync::Arc;
use std::task::{Context, Poll};

use moqt::proto::Version;
use moqt::transport::quic::quinn::quinn::crypto::rustls::NoInitialCipherSuite;
use moqt::transport::quic::quinn::quinn::{
    self, ClientConfig, ConnectionError, ServerConfig, TransportConfig,
};
use moqt::transport::quic::quinn::{self as native, QuinnTransport, rustls, transport_config};
use moqt::transport::web_transport::quinn::{QuinnWebTransport, QuinnWebTransportConnection};
use moqt::transport::web_transport::{WebTransportError, quinn as web};
use moqt::{Error, Runtime};

use crate::simulation::{Options, Simulation, client_tls, server_tls};

pub type Kind = QuinnWebTransport;
pub type Accepted = QuinnWebTransportConnection;

/// What the server gets if the URI has no path: that is how HTTP has it.
pub const NO_PATH: &str = "/";

pub fn client_config(
    tls: rustls::ClientConfig,
    _: &[Version],
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    web::client_config(tls, transport)
}

pub fn server_config(
    tls: rustls::ServerConfig,
    versions: &[Version],
    transport: TransportConfig,
) -> Result<ServerConfig, NoInitialCipherSuite> {
    web::server_config(tls, versions, transport)
}

pub fn kind(runtime: Arc<dyn Runtime>, quic: QuinnTransport, versions: &[Version]) -> Kind {
    QuinnWebTransport::new(runtime, quic, versions)
}

pub fn poll_incoming(server: &Kind, cx: &mut Context<'_>) -> Poll<Option<Accepted>> {
    server.poll_incoming(cx)
}

pub fn quinn(connection: &Accepted) -> Option<&quinn::Connection> {
    connection.quic().quinn()
}

/// What the client's QUIC opens from now on is native.
pub fn use_native_client(simulation: &Simulation, version: Version) {
    let config = native::client_config(client_tls(), &[version], transport_config());
    let quic = simulation.client.quic();
    quic.set_client_config(config.unwrap());
}

/// The server does not know `h3`.
pub fn only_native_server() -> Simulation {
    let simulation = Simulation::new(&Options::new(Version::Draft22));
    let config = native::server_config(server_tls(), Version::ALL, transport_config());
    let endpoint = simulation.server.quic().quinn();
    endpoint.set_server_config(Some(config.unwrap()));
    simulation
}

pub fn few_streams() -> TransportConfig {
    let mut config = transport_config();
    // One is the control stream, and one is that of HTTP/3.
    config.max_concurrent_uni_streams(4_u8.into());
    config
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
    let mut source: Option<&(dyn StdError + 'static)> = error.source();
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<ConnectionError>() {
            return reason_of_quic(error);
        }
        if let Some(WebTransportError::Rejected { status: 400 }) = error.downcast_ref() {
            return Reason::NoCommonVersion;
        }
        source = error.source();
    }
    Reason::Other
}

fn reason_of_quic(error: &ConnectionError) -> Reason {
    match error {
        ConnectionError::ConnectionClosed(close) => match u64::from(close.error_code) {
            2 => Reason::Refused,
            0x178 => Reason::NoHttp,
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
