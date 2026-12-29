//! The transport of our side. The features of this crate say which one it is. A server for
//! WebTransport also takes native QUIC on the same port.

use anyhow::Result;
use moqt::Transport;
use moqt::proto::Version;

use crate::{Certificate, sessions};

/// Then the peer has to use it too, unless we are the server.
pub const IS_WEB_TRANSPORT: bool = cfg!(any(
    feature = "web-transport-quiche",
    feature = "web-transport-quinn"
));

const LOCALHOST: &str = "127.0.0.1:0";

pub(crate) use ours::{client, listen};

#[cfg(feature = "web-transport-quiche")]
mod ours {
    use moqt::transport::web_transport::quiche::{
        QuicheWebTransport, client_config, server_config,
    };

    use super::*;

    pub(crate) fn listen(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let mut config = server_config(versions)?;
        config.load_cert_chain_from_pem_file(&certificate.cert.to_string_lossy())?;
        config.load_priv_key_from_pem_file(&certificate.key.to_string_lossy())?;
        let (runtime, local) = (sessions::runtime()?, LOCALHOST.parse()?);
        let server = QuicheWebTransport::server(runtime, local, config, versions)?;
        Ok(Box::new(server))
    }

    pub(crate) fn client(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let mut config = client_config()?;
        config.load_verify_locations_from_file(&certificate.cert.to_string_lossy())?;
        let (runtime, local) = (sessions::runtime()?, LOCALHOST.parse()?);
        let client = QuicheWebTransport::client(runtime, local, config, versions)?;
        Ok(Box::new(client))
    }
}

#[cfg(all(feature = "web-transport-quinn", not(feature = "web-transport-quiche")))]
mod ours {
    use moqt::transport::quic::quinn::transport_config;
    use moqt::transport::web_transport::quinn::{QuinnWebTransport, client_config, server_config};

    use super::*;

    pub(crate) fn listen(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let tls = sessions::server_tls(&certificate.cert, &certificate.key)?;
        let config = server_config(tls, versions, transport_config())?;
        let (runtime, local) = (sessions::runtime()?, LOCALHOST.parse()?);
        let server = QuinnWebTransport::server(runtime, local, config, versions)?;
        Ok(Box::new(server))
    }

    pub(crate) fn client(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let config = client_config(sessions::client_tls(&certificate.cert)?, transport_config())?;
        let (runtime, local) = (sessions::runtime()?, LOCALHOST.parse()?);
        let client = QuinnWebTransport::client(runtime, local, config, versions)?;
        Ok(Box::new(client))
    }
}

#[cfg(all(
    feature = "transport-quiche",
    not(any(feature = "web-transport-quiche", feature = "web-transport-quinn"))
))]
mod ours {
    use moqt::transport::quic::quiche::{QuicheTransport, client_config, server_config};

    use super::*;

    pub(crate) fn listen(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let mut config = server_config(versions)?;
        config.load_cert_chain_from_pem_file(&certificate.cert.to_string_lossy())?;
        config.load_priv_key_from_pem_file(&certificate.key.to_string_lossy())?;
        let server = QuicheTransport::server(sessions::runtime()?, LOCALHOST.parse()?, config)?;
        Ok(Box::new(server))
    }

    pub(crate) fn client(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let mut config = client_config(versions)?;
        config.load_verify_locations_from_file(&certificate.cert.to_string_lossy())?;
        let client = QuicheTransport::client(sessions::runtime()?, LOCALHOST.parse()?, config)?;
        Ok(Box::new(client))
    }
}

#[cfg(all(
    feature = "transport-quinn",
    not(any(
        feature = "transport-quiche",
        feature = "web-transport-quiche",
        feature = "web-transport-quinn"
    ))
))]
mod ours {
    use moqt::transport::quic::quinn::{
        QuinnTransport, client_config, server_config, transport_config,
    };

    use super::*;

    pub(crate) fn listen(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let tls = sessions::server_tls(&certificate.cert, &certificate.key)?;
        let config = server_config(tls, versions, transport_config())?;
        let server = QuinnTransport::server(sessions::runtime()?, LOCALHOST.parse()?, config)?;
        Ok(Box::new(server))
    }

    pub(crate) fn client(
        certificate: &Certificate,
        versions: &[Version],
    ) -> Result<Box<dyn Transport>> {
        let tls = sessions::client_tls(&certificate.cert)?;
        let config = client_config(tls, versions, transport_config())?;
        let client = QuinnTransport::client(sessions::runtime()?, LOCALHOST.parse()?, config)?;
        Ok(Box::new(client))
    }
}
