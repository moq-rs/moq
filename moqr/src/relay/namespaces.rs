//! Who publishes which namespace, and who wants to hear of namespaces and tracks (4, 7.4).

use std::collections::{BTreeMap, BTreeSet};

use moqp::RequestId;
use moqp::filter::RangeFilters;
use moqp::message::{ControlMessage, Namespace, NamespaceDone};
use moqp::property::Extensions;
use moqp::track::{FullTrackName, TrackNamespace};

use super::{RequestKey, SessionId};

/// A SUBSCRIBE_NAMESPACE.
#[derive(Debug)]
struct NamespaceSubscriber {
    prefix: TrackNamespace,
    /// What it knows of.
    reported: BTreeSet<TrackNamespace>,
    /// Where that is wrong now. It hears of these when it is its turn, and never of what was there
    /// for a moment in between. So there is no queue that somebody could fill.
    changed: BTreeSet<TrackNamespace>,
}

/// A SUBSCRIBE_TRACKS.
#[derive(Debug, Clone)]
pub(super) struct TracksSubscriber {
    pub(super) prefix: TrackNamespace,
    pub(super) forward: bool,
    /// The session has checked them.
    pub(super) range_filters: RangeFilters,
}

impl TracksSubscriber {
    /// The filters for objects are for its session.
    pub(super) fn selects(&self, name: &FullTrackName, extensions: &Extensions) -> bool {
        name.track_namespace.starts_with(&self.prefix)
            && self.range_filters.for_track(extensions).is_some()
    }
}

/// All of both.
#[derive(Debug, Default)]
pub(super) struct Namespaces {
    /// Who publishes a namespace, the last one behind the others.
    publishers: BTreeMap<TrackNamespace, Vec<RequestKey>>,
    subscribers: BTreeMap<RequestKey, NamespaceSubscriber>,
    tracks_subscribers: BTreeMap<RequestKey, TracksSubscriber>,
}

impl Namespaces {
    /// For tests: what is left.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> [(&'static str, usize); 3] {
        [
            ("publishers", self.publishers.len()),
            ("namespace subscribers", self.subscribers.len()),
            ("tracks subscribers", self.tracks_subscribers.len()),
        ]
    }

    // --- PUBLISH_NAMESPACE

    pub(super) fn add_publisher(&mut self, namespace: TrackNamespace, key: RequestKey) {
        self.publishers.entry(namespace).or_default().push(key);
    }

    pub(super) fn remove_publisher(&mut self, namespace: &TrackNamespace, key: RequestKey) {
        if let Some(publishers) = self.publishers.get_mut(namespace) {
            publishers.retain(|publisher| *publisher != key);
            if publishers.is_empty() {
                self.publishers.remove(namespace);
            }
        }
    }

    /// Who may have this track, the best one first: with the longest namespace, and the newest
    /// among those.
    pub(super) fn publishers_of(&self, name: &FullTrackName) -> Vec<SessionId> {
        let fields = &name.track_namespace.0;
        let prefixes = (0..=fields.len()).rev();
        let mut found = Vec::new();
        for prefix in prefixes.map(|len| TrackNamespace::new(fields[..len].iter().cloned())) {
            let publishers = self.publishers.get(&prefix).into_iter().flatten().rev();
            for (session_id, _) in publishers {
                if !found.contains(session_id) {
                    found.push(*session_id);
                }
            }
        }
        found
    }

    // --- SUBSCRIBE_NAMESPACE

    /// The same again with another prefix is an update.
    pub(super) fn subscribe(&mut self, key: RequestKey, prefix: TrackNamespace) {
        let subscriber = self
            .subscribers
            .entry(key)
            .or_insert_with(|| NamespaceSubscriber {
                prefix: prefix.clone(),
                reported: BTreeSet::new(),
                changed: BTreeSet::new(),
            });
        // The others cannot be named any more, so they are gone without a word (9.5.2).
        subscriber.reported.retain(|name| name.starts_with(&prefix));
        subscriber.changed.retain(|name| name.starts_with(&prefix));
        subscriber.prefix = prefix;
        // Everything that it does not know yet.
        let from = self.publishers.range(subscriber.prefix.clone()..);
        for (namespace, publishers) in from {
            if !namespace.starts_with(&subscriber.prefix) {
                break;
            }
            subscriber.check(key.0, namespace, publishers);
        }
    }

    pub(super) fn unsubscribe(&mut self, key: RequestKey) {
        self.subscribers.remove(&key);
    }

    /// This one may have come or gone. Returns all who can have it, and whether there is news for
    /// them now.
    pub(super) fn check(&mut self, namespace: &TrackNamespace) -> Vec<(RequestKey, bool)> {
        let publishers = self.publishers.get(namespace);
        let publishers = publishers.map_or(&[][..], |publishers| publishers);
        let subscribers = self.subscribers.iter_mut();
        let subscribers = subscribers.filter(|(_, it)| namespace.starts_with(&it.prefix));
        subscribers
            .map(|(key, it)| {
                it.check(key.0, namespace, publishers);
                (*key, !it.changed.is_empty())
            })
            .collect()
    }

    pub(super) fn has_news(&self, key: RequestKey) -> bool {
        let subscriber = self.subscribers.get(&key);
        subscriber.is_some_and(|subscriber| !subscriber.changed.is_empty())
    }

    /// What this subscriber should hear next.
    pub(super) fn poll_news(&mut self, key: RequestKey) -> Option<ControlMessage> {
        self.subscribers.get_mut(&key)?.poll_news()
    }

    /// How many changes the subscribers have not heard of.
    pub(super) fn num_changed(&self) -> usize {
        let subscribers = self.subscribers.values();
        subscribers.map(|it| it.changed.len()).sum()
    }

    // --- SUBSCRIBE_TRACKS

    /// The same again is an update.
    pub(super) fn subscribe_tracks(&mut self, key: RequestKey, subscriber: TracksSubscriber) {
        self.tracks_subscribers.insert(key, subscriber);
    }

    pub(super) fn unsubscribe_tracks(&mut self, key: RequestKey) {
        self.tracks_subscribers.remove(&key);
    }

    pub(super) fn tracks_subscriber(&self, key: RequestKey) -> Option<&TracksSubscriber> {
        self.tracks_subscribers.get(&key)
    }

    /// Who wants such a track.
    pub(super) fn tracks_subscribers_of(
        &self,
        name: &FullTrackName,
        extensions: &Extensions,
    ) -> Vec<(RequestKey, TracksSubscriber)> {
        let subscribers = self.tracks_subscribers.iter();
        let subscribers = subscribers.filter(|(_, it)| it.selects(name, extensions));
        subscribers.map(|(key, it)| (*key, it.clone())).collect()
    }

    /// How many ranges the filters of all others have.
    pub(super) fn ranges_besides(&self, key: RequestKey) -> usize {
        let others = self.tracks_subscribers.iter();
        let others = others.filter(|(other, _)| **other != key);
        others.map(|(_, it)| it.range_filters.range_count()).sum()
    }

    /// A SUBSCRIBE_TRACKS of this session for the namespace, and the rest of that behind its
    /// prefix.
    pub(super) fn suffix_for(
        &self,
        session_id: SessionId,
        namespace: &TrackNamespace,
    ) -> Option<(RequestKey, TrackNamespace)> {
        let from = (session_id, RequestId::Local(0));
        let subscribers = self.tracks_subscribers.range(from..);
        let mut subscribers = subscribers.take_while(|((id, _), _)| *id == session_id);
        subscribers.find_map(|(key, it)| Some((*key, namespace.strip_prefix(&it.prefix)?)))
    }
}

impl NamespaceSubscriber {
    /// Whether what it knows of this namespace is still right.
    fn check(
        &mut self,
        session_id: SessionId,
        namespace: &TrackNamespace,
        publishers: &[RequestKey],
    ) {
        // Its own ones, it knows.
        let is_there = publishers.iter().any(|(id, _)| *id != session_id);
        if is_there == self.reported.contains(namespace) {
            self.changed.remove(namespace);
        } else {
            self.changed.insert(namespace.clone());
        }
    }

    fn poll_news(&mut self) -> Option<ControlMessage> {
        loop {
            let namespace = self.changed.pop_first()?;
            let Some(suffix) = namespace.strip_prefix(&self.prefix) else {
                continue;
            };
            return Some(if self.reported.remove(&namespace) {
                ControlMessage::NamespaceDone(NamespaceDone::new(suffix))
            } else {
                self.reported.insert(namespace);
                ControlMessage::Namespace(Namespace::new(suffix))
            });
        }
    }
}
