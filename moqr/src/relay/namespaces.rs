//! Who publishes which namespace, and who wants to hear of namespaces and tracks (4, 7.4).

use std::collections::{BTreeMap, BTreeSet};

use moqp::{
    ControlMessage, Extensions, FullTrackName, Namespace, NamespaceDone, RangeFilters, RequestId,
    TrackNamespace,
};

use super::{RequestKey, SessionId};

/// A SUBSCRIBE_NAMESPACE.
#[derive(Debug)]
struct NamespaceSubscriber {
    prefix: TrackNamespace,
    /// What it knows of.
    reported: BTreeSet<TrackNamespace>,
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
            });
        // The others cannot be named any more, so they are gone without a word (9.5.2).
        subscriber.reported.retain(|name| name.starts_with(&prefix));
        subscriber.prefix = prefix;
    }

    pub(super) fn unsubscribe(&mut self, key: RequestKey) {
        self.subscribers.remove(&key);
    }

    /// Everything that this subscriber does not know yet.
    pub(super) fn news_for(&mut self, key: RequestKey) -> Vec<ControlMessage> {
        let Some(subscriber) = self.subscribers.get_mut(&key) else {
            return Vec::new();
        };
        let from = self.publishers.range(subscriber.prefix.clone()..);
        let prefix = subscriber.prefix.clone();
        let matching = from.take_while(|(namespace, _)| namespace.starts_with(&prefix));
        matching
            .filter_map(|(namespace, publishers)| subscriber.news(key.0, namespace, publishers))
            .collect()
    }

    /// This one may have come or gone: who wants to hear of it, and what.
    pub(super) fn news_of(
        &mut self,
        namespace: &TrackNamespace,
    ) -> Vec<(RequestKey, ControlMessage)> {
        let publishers = self.publishers.get(namespace);
        let publishers = publishers.map_or(&[][..], |publishers| publishers);
        let subscribers = self.subscribers.iter_mut();
        subscribers
            .filter_map(|(key, it)| Some((*key, it.news(key.0, namespace, publishers)?)))
            .collect()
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
    /// What it has to hear of this namespace.
    fn news(
        &mut self,
        session_id: SessionId,
        namespace: &TrackNamespace,
        publishers: &[RequestKey],
    ) -> Option<ControlMessage> {
        // Its own ones, it knows.
        let is_there = publishers.iter().any(|(id, _)| *id != session_id);
        let suffix = namespace.strip_prefix(&self.prefix)?;
        if is_there {
            let is_new = self.reported.insert(namespace.clone());
            is_new.then(|| ControlMessage::Namespace(Namespace::new(suffix)))
        } else {
            let was_there = self.reported.remove(namespace);
            was_there.then(|| ControlMessage::NamespaceDone(NamespaceDone::new(suffix)))
        }
    }
}
