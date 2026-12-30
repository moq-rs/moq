//! Which namespaces there are, from all who tell us (4).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::{RequestId, TrackNamespace};

/// The namespaces that others publish, each one once.
///
/// The same namespace can come from several sources: from a PUBLISH_NAMESPACE and from the
/// NAMESPACE messages of a SUBSCRIBE_NAMESPACE, or from several sessions of a relay. It is there
/// as long as one of them has it.
///
/// `S` names a source. For one session it is the ID of the request; for several, it has to say
/// which session, too. The sessions limit how much a source can report.
#[derive(Debug, Clone)]
pub struct KnownNamespaces<S = RequestId> {
    sources: BTreeMap<TrackNamespace, BTreeSet<S>>,
}

impl<S> Default for KnownNamespaces<S> {
    fn default() -> Self {
        Self {
            sources: BTreeMap::new(),
        }
    }
}

impl<S: Ord> KnownNamespaces<S> {
    /// `true`: nobody has reported it before.
    pub fn insert(&mut self, source: S, namespace: TrackNamespace) -> bool {
        let sources = self.sources.entry(namespace).or_default();
        sources.insert(source) && sources.len() == 1
    }

    /// `true`: it is gone. `false`: another source still has it, or this one never had it.
    pub fn remove(&mut self, source: &S, namespace: &TrackNamespace) -> bool {
        let Some(sources) = self.sources.get_mut(namespace) else {
            return false;
        };
        let is_gone = sources.remove(source) && sources.is_empty();
        if is_gone {
            self.sources.remove(namespace);
        }
        is_gone
    }

    /// A request or a session has ended. Returns the namespaces that are gone now.
    pub fn remove_source(&mut self, source: &S) -> Vec<TrackNamespace> {
        let mut gone = Vec::new();
        self.sources.retain(|namespace, sources| {
            let is_gone = sources.remove(source) && sources.is_empty();
            gone.extend(is_gone.then(|| namespace.clone()));
            !is_gone
        });
        gone
    }

    pub fn contains(&self, namespace: &TrackNamespace) -> bool {
        self.sources.contains_key(namespace)
    }

    /// Those that a SUBSCRIBE_NAMESPACE with this prefix asks for, in order.
    pub fn matching<'a>(
        &'a self,
        prefix: &'a TrackNamespace,
    ) -> impl Iterator<Item = &'a TrackNamespace> {
        // They follow the prefix directly.
        let from = self
            .sources
            .range((Bound::Included(prefix), Bound::Unbounded));
        from.map(|(namespace, _)| namespace)
            .take_while(|namespace| namespace.starts_with(prefix))
    }
}
