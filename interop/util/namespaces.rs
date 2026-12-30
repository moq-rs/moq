use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use moqt::proto::{
    PublishNamespaceOk, RequestError, RequestErrorCode, SubscribeNamespaceOk, TrackNamespace,
};
use moqt::{MoQSession, NamespacePublishHandle, PublishedNamespace, Request};
use tokio::sync::watch;

/// A small relay for namespaces, and for nothing else. It tells whoever asks which ones its
/// clients have. If two of them have the same one, it is gone when both have withdrawn it.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Namespaces {
    /// How many clients have each of them.
    counts: Arc<watch::Sender<BTreeMap<TrackNamespace, usize>>>,
}

impl Namespaces {
    /// Until the session ends.
    pub async fn serve(&self, session: MoQSession) -> Result<()> {
        while let Some(request) = session.next_request().await? {
            match request {
                Request::PublishNamespace(request) => {
                    let namespace = request.track_namespace.clone();
                    let published = request.accept(PublishNamespaceOk::default())?;
                    tokio::spawn(self.clone().keep(namespace, published));
                }
                Request::SubscribeNamespace(request) => {
                    let prefix = request.track_namespace_prefix.clone();
                    let subscriber = request.accept(SubscribeNamespaceOk::default())?;
                    tokio::spawn(report(self.counts.subscribe(), prefix, subscriber));
                }
                other => {
                    let code = RequestErrorCode::DOES_NOT_EXIST;
                    other.reject(RequestError::new(code, "only namespaces"))?;
                }
            }
        }
        Ok(())
    }

    /// Until the publisher withdraws it, or its session ends.
    async fn keep(self, namespace: TrackNamespace, mut published: PublishedNamespace) {
        self.counts.send_modify(|counts| {
            *counts.entry(namespace.clone()).or_default() += 1;
        });
        let _ = published.closed().await;
        self.counts.send_modify(|counts| {
            if let Some(count) = counts.get_mut(&namespace) {
                *count -= 1;
            }
            counts.retain(|_, count| *count > 0);
        });
    }
}

/// Until the subscriber has enough.
async fn report(
    mut counts: watch::Receiver<BTreeMap<TrackNamespace, usize>>,
    prefix: TrackNamespace,
    mut subscriber: NamespacePublishHandle,
) -> Result<()> {
    let mut reported = BTreeSet::new();
    loop {
        let now: BTreeSet<_> = {
            let counts = counts.borrow_and_update();
            let matching = counts.keys().filter(|name| name.starts_with(&prefix));
            matching.cloned().collect()
        };
        for namespace in reported.difference(&now) {
            subscriber.namespace_done(namespace)?;
        }
        for namespace in now.difference(&reported) {
            subscriber.namespace(namespace)?;
        }
        reported = now;
        tokio::select! {
            changed = counts.changed() => changed?,
            _ = subscriber.closed() => return Ok(()),
        }
    }
}
