//! The settings of `quiche` that suit MOQT.

#[cfg(not(windows))]
use boring::ssl::{SslContextBuilder, SslMethod};
use moqp::Version;
use quiche::Config;

use crate::transport::{MAX_DATA_STREAMS, MAX_REQUEST_STREAMS};

/// Received data of one stream that waits in `quiche`.
const STREAM_WINDOW: u64 = 1 << 20;

/// The same for the whole connection. It is much more than the session holds itself,
/// so that streams that nobody reads do not hold up the control messages.
const RECEIVE_WINDOW: u64 = 128 << 20;

/// Datagrams of the application that wait, in each direction.
const MAX_DATAGRAMS: usize = 1024;

/// In milliseconds. A connection that is silent keeps itself alive.
const IDLE_TIMEOUT: u64 = 30_000;

/// What Ethernet can carry, without the headers of IP and UDP.
pub(super) const MAX_PACKET: usize = 1472;

/// The same with IPv6. `quiche` looks for the largest size up to this one that the path can
/// carry.
const MAX_SENT_PACKET: usize = 1452;

/// What every path of QUIC can carry.
pub(super) const MIN_PACKET: usize = 1200;

/// Creates the configuration of a client that offers these versions, by ALPN, the best one first.
///
/// The server has to have a certificate that the system trusts, or one from
/// `Config::load_verify_locations_from_file`.
///
/// On Windows, such a client cannot connect to a host that is an IP address. That needs a TLS
/// context of `boring`, which does not know whom Windows trusts: see [`configure`].
pub fn client_config(versions: &[Version]) -> quiche::Result<Config> {
    client_config_for(&alpn(versions))
}

pub(in crate::transport) fn client_config_for(protocols: &[&[u8]]) -> quiche::Result<Config> {
    let mut config = new_client_config()?;
    configure_for(&mut config, protocols)?;
    config.verify_peer(true); // `quiche` trusts everybody without this.
    Ok(config)
}

/// Only a TLS context of `boring` lets us say which IP address the certificate has to be for.
#[cfg(not(windows))]
fn new_client_config() -> quiche::Result<Config> {
    let tls = SslContextBuilder::new(SslMethod::tls()).and_then(|mut tls| {
        // As `Config::new` does it.
        tls.set_default_verify_paths()?;
        Ok(tls)
    });
    let tls = tls.map_err(|_| quiche::Error::TlsFail)?;
    Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, tls)
}

#[cfg(windows)]
fn new_client_config() -> quiche::Result<Config> {
    Config::new(quiche::PROTOCOL_VERSION)
}

/// Creates the configuration of a server that accepts these versions, by ALPN. The first one of the
/// client that is among them is chosen.
///
/// It still needs a certificate and its key.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::Version;
/// use moqt::transport::quic::quiche::{quiche, server_config};
///
/// let mut config = server_config(Version::ALL)?;
/// config.load_cert_chain_from_pem_file("cert.pem")?;
/// config.load_priv_key_from_pem_file("key.pem")?;
/// # Ok::<(), quiche::Error>(())
/// ```
pub fn server_config(versions: &[Version]) -> quiche::Result<Config> {
    server_config_for(&alpn(versions))
}

pub(in crate::transport) fn server_config_for(protocols: &[&[u8]]) -> quiche::Result<Config> {
    let mut config = Config::new(quiche::PROTOCOL_VERSION)?;
    configure_for(&mut config, protocols)?;
    Ok(config)
}

/// Changes the settings of a `Config` in the same way, for example one with its own TLS context,
/// from `Config::with_boring_ssl_ctx_builder`.
///
/// This does not touch `verify_peer`. A client has to turn it on: without it, `quiche` does not
/// check who the server is.
pub fn configure(config: &mut Config, versions: &[Version]) -> quiche::Result<()> {
    configure_for(config, &alpn(versions))
}

pub(in crate::transport) fn alpn(versions: &[Version]) -> Vec<&'static [u8]> {
    let names = versions.iter().map(|version| version.alpn());
    names.map(str::as_bytes).collect()
}

pub(in crate::transport) fn configure_for(
    config: &mut Config,
    protocols: &[&[u8]],
) -> quiche::Result<()> {
    config.set_application_protos(protocols)?;
    config.set_max_idle_timeout(IDLE_TIMEOUT);
    config.set_initial_max_streams_uni(MAX_DATA_STREAMS.into());
    config.set_initial_max_streams_bidi(MAX_REQUEST_STREAMS.into());
    config.set_initial_max_stream_data_uni(STREAM_WINDOW);
    config.set_initial_max_stream_data_bidi_local(STREAM_WINDOW);
    config.set_initial_max_stream_data_bidi_remote(STREAM_WINDOW);
    config.set_max_stream_window(STREAM_WINDOW);
    config.set_initial_max_data(RECEIVE_WINDOW);
    config.set_max_connection_window(RECEIVE_WINDOW);
    config.enable_dgram(true, MAX_DATAGRAMS, MAX_DATAGRAMS);
    config.set_max_recv_udp_payload_size(MAX_PACKET);
    config.set_max_send_udp_payload_size(MAX_SENT_PACKET);
    config.discover_pmtu(true);
    Ok(())
}
