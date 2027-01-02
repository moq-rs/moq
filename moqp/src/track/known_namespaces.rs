//! Which namespaces there are, according to all who report them (section 4).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::RequestId;
use crate::track::TrackNamespace;

/// The namespaces that others publish, each one once.
///
/// The same namespace can come from several sources: from a PUBLISH_NAMESPACE and from the answers
/// to a SUBSCRIBE_NAMESPACE, or from several sessions of a relay. It is known for as long as one of
/// them has it.
///
/// `S` names a source. For one session, that is the ID of the request. For several sessions, it
/// also has to say which session.
///
/// How much one source can report is limited by
/// [`MoQSettings::max_namespace_bytes`](crate::settings::MoQSettings::max_namespace_bytes), not here.
///
/// # Examples
///
/// ```
/// use moqp::RequestId;
/// use moqp::track::{KnownNamespaces, TrackNamespace};
///
/// let (one, two) = (RequestId::Peer(0), RequestId::Local(0));
/// let meeting = TrackNamespace::new(["example.com", "meeting"]);
///
/// let mut known = KnownNamespaces::default();
/// assert!(known.insert(one, meeting.clone())); // It is new.
/// assert!(!known.insert(two, meeting.clone()));
/// assert!(!known.remove(&one, &meeting)); // The other one still has it.
/// assert_eq!(known.remove_source(&two), [meeting]);
/// ```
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
    /// Adds a namespace that a source has reported. Returns `true` if nobody has reported it
    /// before.
    pub fn insert(&mut self, source: S, namespace: TrackNamespace) -> bool {
        let sources = self.sources.entry(namespace).or_default();
        sources.insert(source) && sources.len() == 1
    }

    /// Removes a namespace that a source does not have any more.
    ///
    /// Returns `true` if it is gone, and `false` if another source still has it, or this one never
    /// had it.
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

    /// Removes a source, whose request or session has ended. Returns the namespaces that are gone
    /// with it.
    pub fn remove_source(&mut self, source: &S) -> Vec<TrackNamespace> {
        let mut gone = Vec::new();
        self.sources.retain(|namespace, sources| {
            let is_gone = sources.remove(source) && sources.is_empty();
            gone.extend(is_gone.then(|| namespace.clone()));
            !is_gone
        });
        gone
    }

    /// Returns `true` if at least one source has the namespace.
    pub fn contains(&self, namespace: &TrackNamespace) -> bool {
        self.sources.contains_key(namespace)
    }

    /// Returns the namespaces below a prefix in order, as a SUBSCRIBE_NAMESPACE asks for them.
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
