use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use moqt::proto::code::RequestErrorCode;
use moqt::proto::message::{PublishNamespaceOk, RequestError, SubscribeNamespaceOk};
use moqt::proto::track::{KnownNamespaces, TrackNamespace};
use moqt::{MoQTSession, NamespacePublishHandle, PublishedNamespace, Request};
use tokio::sync::watch;

/// A small relay for namespaces, and for nothing else. It tells whoever asks which ones its
/// clients have. If two of them have the same one, it is gone when both have withdrawn it.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Namespaces {
    /// Each PUBLISH_NAMESPACE, of any session, is a source with a number.
    known: Arc<watch::Sender<KnownNamespaces<u64>>>,
}

impl Namespaces {
    /// Until the session ends.
    pub async fn serve(&self, session: MoQTSession) -> Result<()> {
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
                    tokio::spawn(report(self.known.subscribe(), prefix, subscriber));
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
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let source = NEXT.fetch_add(1, Ordering::Relaxed);
        self.known.send_modify(|known| {
            known.insert(source, namespace);
        });
        let _ = published.closed().await;
        self.known.send_modify(|known| {
            known.remove_source(&source);
        });
    }
}

/// Until the subscriber has enough.
async fn report(
    mut known: watch::Receiver<KnownNamespaces<u64>>,
    prefix: TrackNamespace,
    mut subscriber: NamespacePublishHandle,
) -> Result<()> {
    let mut reported = BTreeSet::new();
    loop {
        let now: BTreeSet<_> = known
            .borrow_and_update()
            .matching(&prefix)
            .cloned()
            .collect();
        for namespace in reported.difference(&now) {
            subscriber.namespace_done(namespace)?;
        }
        for namespace in now.difference(&reported) {
            subscriber.namespace(namespace)?;
        }
        reported = now;
        tokio::select! {
            changed = known.changed() => changed?,
            _ = subscriber.closed() => return Ok(()),
        }
    }
}
