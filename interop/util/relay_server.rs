use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use moqr::{CacheSettings, MoQRelay, RelaySettings};
use moqt::proto::{Goaway, Version};
use moqt::{Config, MoQTSession, Transport, mode};
use tokio::task::AbortHandle;

use super::relay::Relay;
use super::{Certificate, connect, sessions, transport};

/// Our own relay, at any path. Its sessions end when this is dropped.
#[derive(Debug)]
pub struct RelayServer {
    relay: Relay,
    transport: Arc<dyn Transport>,
    certificate: Certificate,
    versions: Vec<Version>,
    accept: AbortHandle,
}

impl RelayServer {
    /// It listens when this returns. Its cache has room for all of the tests' tracks.
    pub fn new(versions: &[Version]) -> Result<Self> {
        let mut cache = CacheSettings::default();
        cache.max_cached_groups_per_track = 100;
        let mut settings = RelaySettings::default();
        settings.cache = Some(cache);
        Self::with_settings(versions, settings)
    }

    pub fn with_settings(versions: &[Version], settings: RelaySettings) -> Result<Self> {
        let certificate = Certificate::new()?;
        let transport: Arc<dyn Transport> = transport::listen(&certificate, versions)?.into();
        let relay = Relay::new(sessions::runtime()?, settings);
        let accept = tokio::spawn(accept_all(relay.clone(), transport.clone())).abort_handle();
        Ok(Self {
            relay,
            transport,
            certificate,
            versions: versions.to_vec(),
            accept,
        })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.transport.local_addr()?.port())
    }

    /// A session of ours as its client.
    pub async fn connect(&self) -> Result<MoQTSession> {
        self.connect_with(&self.versions).await
    }

    pub async fn connect_with(&self, versions: &[Version]) -> Result<MoQTSession> {
        connect(self.port()?, "/moq-relay", &self.certificate, versions).await
    }

    pub fn goaway(&self) {
        self.relay.goaway(&Goaway::default());
    }

    /// Closes all sessions.
    pub async fn close(&self) {
        self.relay.close().await;
    }

    /// Until the relay is as it should be.
    pub async fn wait_until(&self, condition: impl Fn(&MoQRelay) -> bool) {
        while !self.relay.with(&condition) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.accept.abort();
        self.transport.close();
    }
}

async fn accept_all(relay: Relay, transport: Arc<dyn Transport>) -> Result<()> {
    loop {
        let connection = std::future::poll_fn(|cx| transport.poll_accept(cx)).await;
        let connection = connection.context("no connection")?;
        let relay = relay.clone();
        tokio::spawn(async move {
            let runtime = sessions::runtime()?;
            let session =
                MoQTSession::<mode::Relay>::accept(runtime, connection, Config::default()).await?;
            let result = relay.run(session).await;
            log::info!("a session of the relay has ended: {result:?}");
            anyhow::Ok(())
        });
    }
}
