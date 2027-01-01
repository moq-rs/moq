//! Who publishes which namespace, and who wants to know (4, 7.4).

use std::collections::BTreeSet;

use moqp::{
    ControlMessage, Extensions, FullTrackName, Namespace, NamespaceDone, PublishBlocked,
    PublishNamespace, PublishNamespaceOk, RangeFilters, RequestError, RequestErrorCode,
    RequestUpdateOk, RequestUpdateParameters, SubscribeNamespace, SubscribeNamespaceOk,
    SubscribeTracks, SubscribeTracksOk, TrackNamespace,
};

use super::{MoQRelay, Request, RequestKey, SessionId, TrackId};

/// A SUBSCRIBE_NAMESPACE.
#[derive(Debug)]
pub(super) struct NamespaceSubscriber {
    prefix: TrackNamespace,
    /// What it knows of.
    reported: BTreeSet<TrackNamespace>,
}

/// A SUBSCRIBE_TRACKS.
#[derive(Debug, Clone)]
pub(super) struct TracksSubscriber {
    prefix: TrackNamespace,
    pub(super) forward: bool,
    /// The session has checked them.
    range_filters: RangeFilters,
}

impl TracksSubscriber {
    /// The filters for objects are for its session.
    pub(super) fn selects(&self, name: &FullTrackName, extensions: &Extensions) -> bool {
        name.track_namespace.starts_with(&self.prefix)
            && self.range_filters.for_track(extensions).is_some()
    }
}

impl MoQRelay {
    pub(super) fn is_allowed(&self, namespace: &TrackNamespace) -> bool {
        namespace.starts_with(&self.settings.allowed_namespace_prefix)
    }

    // --- PUBLISH_NAMESPACE

    pub(super) fn on_publish_namespace(&mut self, key: RequestKey, request: PublishNamespace) {
        let namespace = request.track_namespace;
        if !self.is_allowed(&namespace) {
            let reason = "this namespace may not be published here";
            return self
                .peers
                .reject(key, RequestErrorCode::UNAUTHORIZED, reason);
        }
        self.peers.answer(
            key,
            ControlMessage::PublishNamespaceOk(PublishNamespaceOk::default()),
        );
        self.peers
            .set_request(key, Request::PublishNamespace(namespace.clone()));
        let publishers = self.publishers.entry(namespace.clone()).or_default();
        publishers.push(key);
        self.report_namespace(&namespace);
        self.on_new_publisher(&namespace);
    }

    pub(super) fn remove_namespace(&mut self, namespace: &TrackNamespace, key: RequestKey) {
        if let Some(publishers) = self.publishers.get_mut(namespace) {
            publishers.retain(|publisher| *publisher != key);
            if publishers.is_empty() {
                self.publishers.remove(namespace);
            }
        }
        self.report_namespace(namespace);
    }

    /// Who may have this track, the best one first: with the longest namespace, and the newest
    /// among those. A session is never asked for its own request.
    pub(super) fn publishers_of(&self, name: &FullTrackName, asks: SessionId) -> Vec<SessionId> {
        let fields = &name.track_namespace.0;
        let prefixes = (0..=fields.len()).rev();
        let mut found = Vec::new();
        for prefix in prefixes.map(|len| TrackNamespace::new(fields[..len].iter().cloned())) {
            let publishers = self.publishers.get(&prefix).into_iter().flatten().rev();
            for (session_id, _) in publishers {
                if *session_id != asks
                    && !found.contains(session_id)
                    && self.peers.is_usable(*session_id)
                {
                    found.push(*session_id);
                }
            }
        }
        found
    }

    // --- SUBSCRIBE_NAMESPACE

    pub(super) fn on_subscribe_namespace(&mut self, key: RequestKey, request: SubscribeNamespace) {
        let subscriber = NamespaceSubscriber {
            prefix: request.track_namespace_prefix,
            reported: BTreeSet::new(),
        };
        self.peers.answer(
            key,
            ControlMessage::SubscribeNamespaceOk(SubscribeNamespaceOk::default()),
        );
        self.peers.set_request(key, Request::SubscribeNamespace);
        self.namespace_subscribers.insert(key, subscriber);
        self.report_all(key);
    }

    pub(super) fn on_namespace_update(
        &mut self,
        update: RequestKey,
        key: RequestKey,
        params: RequestUpdateParameters,
    ) {
        self.peers.answer(
            update,
            ControlMessage::RequestUpdateOk(RequestUpdateOk::default()),
        );
        if let Some(prefix) = params.track_namespace_prefix
            && let Some(subscriber) = self.namespace_subscribers.get_mut(&key)
        {
            // The others cannot be named any more, so they are gone without a word (9.5.2).
            subscriber.reported.retain(|name| name.starts_with(&prefix));
            subscriber.prefix = prefix;
            self.report_all(key);
        }
    }

    /// Everything that it does not know yet.
    fn report_all(&mut self, key: RequestKey) {
        let Some(subscriber) = self.namespace_subscribers.get(&key) else {
            return;
        };
        let prefix = &subscriber.prefix;
        let matching = self.publishers.range(prefix.clone()..);
        let matching = matching.map(|(namespace, _)| namespace);
        let matching = matching.take_while(|namespace| namespace.starts_with(prefix));
        for namespace in matching.cloned().collect::<Vec<_>>() {
            self.report(key, &namespace);
        }
    }

    /// It may have come or gone. Everybody hears of it who wants to.
    fn report_namespace(&mut self, namespace: &TrackNamespace) {
        for key in self
            .namespace_subscribers
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.report(key, namespace);
        }
    }

    fn report(&mut self, key: RequestKey, namespace: &TrackNamespace) {
        // Its own ones, it knows.
        let mut publishers = self.publishers.get(namespace).into_iter().flatten();
        let is_there = publishers.any(|(session_id, _)| *session_id != key.0);
        let Some(subscriber) = self.namespace_subscribers.get_mut(&key) else {
            return;
        };
        let Some(suffix) = namespace.strip_prefix(&subscriber.prefix) else {
            return;
        };
        let message = if is_there {
            if !subscriber.reported.insert(namespace.clone()) {
                return;
            }
            ControlMessage::Namespace(Namespace::new(suffix))
        } else {
            if !subscriber.reported.remove(namespace) {
                return;
            }
            ControlMessage::NamespaceDone(NamespaceDone::new(suffix))
        };
        self.peers.answer(key, message);
    }

    // --- SUBSCRIBE_TRACKS

    pub(super) fn on_subscribe_tracks(&mut self, key: RequestKey, request: SubscribeTracks) {
        let filters = RangeFilters::try_from(&request.params.range_filters[..]);
        let filters = filters.map_err(RequestError::from);
        let range_filters = match filters.and_then(|filters| self.check_filters(key, filters)) {
            Ok(range_filters) => range_filters,
            Err(error) => return self.peers.answer(key, ControlMessage::RequestError(error)),
        };
        let subscriber = TracksSubscriber {
            prefix: request.track_namespace_prefix,
            forward: request.params.forward.unwrap_or(true),
            range_filters,
        };
        self.peers.answer(
            key,
            ControlMessage::SubscribeTracksOk(SubscribeTracksOk::default()),
        );
        self.peers.set_request(key, Request::SubscribeTracks);
        self.tracks_subscribers.insert(key, subscriber);
        self.offer_all(key, None);
    }

    pub(super) fn on_tracks_update(
        &mut self,
        update: RequestKey,
        key: RequestKey,
        params: RequestUpdateParameters,
    ) {
        let Some(old) = self.tracks_subscribers.get(&key).cloned() else {
            return;
        };
        let mut range_filters = old.range_filters.clone();
        let updated = range_filters.update(&params.range_filters);
        let updated = updated.map_err(RequestError::from);
        let range_filters = match updated.and_then(|()| self.check_filters(key, range_filters)) {
            Ok(range_filters) => range_filters,
            // The session ends the request then.
            Err(error) => {
                return self
                    .peers
                    .answer(update, ControlMessage::RequestError(error));
            }
        };
        self.peers.answer(
            update,
            ControlMessage::RequestUpdateOk(RequestUpdateOk::default()),
        );
        // For the tracks that come from now on.
        let new = TracksSubscriber {
            prefix: params.track_namespace_prefix.unwrap_or(old.prefix.clone()),
            forward: params.forward.unwrap_or(old.forward),
            range_filters,
        };
        self.tracks_subscribers.insert(key, new);
        self.offer_all(key, Some(&old));
    }

    /// Whether there is room for those of one more SUBSCRIBE_TRACKS, or for new ones of `key`.
    fn check_filters(
        &self,
        key: RequestKey,
        filters: RangeFilters,
    ) -> Result<RangeFilters, RequestError> {
        let others = self.tracks_subscribers.iter();
        let others = others.filter(|(other, _)| **other != key);
        let others = others.map(|(_, subscriber)| subscriber.range_filters.range_count());
        let new = filters.range_count();
        if new > 0 && new + others.sum::<usize>() > self.settings.max_tracks_filter_ranges {
            let reason = "too many filters for tracks here";
            return Err(RequestError::new(
                RequestErrorCode::CONFLICTING_FILTERS,
                reason,
            ));
        }
        Ok(filters)
    }

    pub(super) fn selects(&self, subscriber: &TracksSubscriber, track_id: TrackId) -> bool {
        let Some(track) = self.tracks.get(&track_id) else {
            return false;
        };
        let extensions = track.forwarder.as_ref().map(|it| it.extensions());
        extensions.is_some_and(|extensions| subscriber.selects(&track.name, extensions))
    }

    /// The tracks that are there already, but not those that were offered before the update: it
    /// may have declined them.
    fn offer_all(&mut self, key: RequestKey, old: Option<&TracksSubscriber>) {
        let Some(subscriber) = self.tracks_subscribers.get(&key).cloned() else {
            return;
        };
        let tracks = self.names.iter().filter(|(_, track)| {
            self.selects(&subscriber, **track) && old.is_none_or(|old| !self.selects(old, **track))
        });
        let mut tracks: Vec<_> = tracks.map(|(_, track)| *track).collect();
        tracks.sort_unstable();
        for track in tracks {
            self.offer(track, key, &subscriber);
            self.after_track(track);
        }
    }

    /// A new PUBLISH, for all who want it. The caller has to call `after_track`.
    pub(super) fn offer_track(&mut self, track: TrackId) {
        let subscribers = self.tracks_subscribers.iter();
        let subscribers = subscribers.filter(|(_, subscriber)| self.selects(subscriber, track));
        let subscribers = subscribers.map(|(key, subscriber)| (*key, subscriber.clone()));
        for (key, subscriber) in subscribers.collect::<Vec<_>>() {
            self.offer(track, key, &subscriber);
        }
    }

    /// Our PUBLISH could not be sent, so the subscriber learns at least that there is such a track
    /// (9.19).
    pub(super) fn report_blocked(&mut self, session_id: SessionId, name: &FullTrackName) {
        let from = (session_id, moqp::RequestId::Local(0));
        let subscribers = self.tracks_subscribers.range(from..);
        let mut subscribers = subscribers.take_while(|((id, _), _)| *id == session_id);
        let found = subscribers.find_map(|(key, subscriber)| {
            let suffix = name.track_namespace.strip_prefix(&subscriber.prefix)?;
            Some((*key, suffix))
        });
        if let Some((key, suffix)) = found {
            let blocked = PublishBlocked::new(suffix, name.track_name.clone());
            self.peers
                .answer(key, ControlMessage::PublishBlocked(blocked));
        }
    }
}
