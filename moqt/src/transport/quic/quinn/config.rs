//! The settings of `quinn` that suit MOQT.

use std::sync::Arc;
use std::time::Duration;

use moqp::Version;
use quinn::crypto::rustls::{NoInitialCipherSuite, QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, IdleTimeout, ServerConfig, TransportConfig, VarInt};

/// Streams of each kind that the peer can have open.
const MAX_STREAMS: u32 = 1024;

/// Received data of one stream that waits in `quinn`.
const STREAM_WINDOW: u32 = 1 << 20;

/// The same for the whole connection. It is much more than the session holds itself,
/// so that streams that nobody reads do not hold up the control messages.
const RECEIVE_WINDOW: u32 = 128 << 20;

/// Clients that wait until the application accepts them. More are refused.
const MAX_INCOMING: usize = 1024;

/// Bytes that wait for a connection until the application accepts it. A client has
/// little to say before the handshake.
const INCOMING_BUFFER: u64 = 64 << 10;

/// The same for all of them together.
const INCOMING_BUFFERS: u64 = 16 << 20;

/// The settings of `quinn` that suit MOQT. Change them before they go into
/// `client_config` or `server_config`. `send_window` has no effect.
pub fn transport_config() -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_uni_streams(MAX_STREAMS.into())
        .max_concurrent_bidi_streams(MAX_STREAMS.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(RECEIVE_WINDOW.into())
        // A subscription can be silent for a long time.
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(30_000))));
    config
}

pub(in crate::transport) fn alpn(versions: &[Version]) -> Vec<Vec<u8>> {
    let names = versions.iter().map(|version| version.alpn());
    names.map(|name| name.as_bytes().to_vec()).collect()
}

/// Offers these versions, by ALPN. The server chooses.
pub fn client_config(
    tls: rustls::ClientConfig,
    versions: &[Version],
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    client_config_for(tls, alpn(versions), transport)
}

pub(in crate::transport) fn client_config_for(
    mut tls: rustls::ClientConfig,
    protocols: Vec<Vec<u8>>,
    transport: TransportConfig,
) -> Result<ClientConfig, NoInitialCipherSuite> {
    tls.alpn_protocols = protocols;
    let tls = QuicClientConfig::try_from(tls)?;
    let mut config = ClientConfig::new(Arc::new(tls));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Accepts these versions, by ALPN. If the client offers several, the first one
/// here wins.
pub fn server_config(
    tls: rustls::ServerConfig,
    versions: &[Version],
    transport: TransportConfig,
) -> Result<ServerConfig, NoInitialCipherSuite> {
    server_config_for(tls, alpn(versions), transport)
}

pub(in crate::transport) fn server_config_for(
    mut tls: rustls::ServerConfig,
    protocols: Vec<Vec<u8>>,
    transport: TransportConfig,
) -> Result<ServerConfig, NoInitialCipherSuite> {
    tls.alpn_protocols = protocols;
    let tls = QuicServerConfig::try_from(tls)?;
    let mut config = ServerConfig::with_crypto(Arc::new(tls));
    config
        .transport_config(Arc::new(transport))
        .max_incoming(MAX_INCOMING)
        .incoming_buffer_size(INCOMING_BUFFER)
        .incoming_buffer_size_total(INCOMING_BUFFERS);
    Ok(config)
}
