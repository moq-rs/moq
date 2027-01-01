//! SUBSCRIBE_TRACKS: who wants every track below a prefix, and gets a PUBLISH for each (7.5).

use moqp::{
    ControlMessage, FullTrackName, PublishBlocked, RangeFilters, RequestError, RequestErrorCode,
    RequestUpdateOk, RequestUpdateParameters, SubscribeTracks, SubscribeTracksOk,
};

use super::namespaces::TracksSubscriber;
use super::peers::Request;
use super::{MoQRelay, RequestKey, SessionId, TrackId};

impl MoQRelay {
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
        let ok = ControlMessage::SubscribeTracksOk(SubscribeTracksOk::default());
        self.peers.answer(key, ok);
        self.peers.set_request(key, Request::SubscribeTracks);
        self.namespaces.subscribe_tracks(key, subscriber);
        self.offer_all(key, None);
    }

    pub(super) fn on_tracks_update(
        &mut self,
        update: RequestKey,
        key: RequestKey,
        params: RequestUpdateParameters,
    ) {
        let Some(old) = self.namespaces.tracks_subscriber(key).cloned() else {
            return;
        };
        let mut range_filters = old.range_filters.clone();
        let updated = range_filters.update(&params.range_filters);
        let updated = updated.map_err(RequestError::from);
        let range_filters = match updated.and_then(|()| self.check_filters(key, range_filters)) {
            Ok(range_filters) => range_filters,
            // The session ends the request then.
            Err(error) => {
                let error = ControlMessage::RequestError(error);
                return self.peers.answer(update, error);
            }
        };
        let ok = ControlMessage::RequestUpdateOk(RequestUpdateOk::default());
        self.peers.answer(update, ok);
        // For the tracks that come from now on.
        let new = TracksSubscriber {
            prefix: params.track_namespace_prefix.unwrap_or(old.prefix.clone()),
            forward: params.forward.unwrap_or(old.forward),
            range_filters,
        };
        self.namespaces.subscribe_tracks(key, new);
        self.offer_all(key, Some(&old));
    }

    /// Whether there is room for those of one more SUBSCRIBE_TRACKS, or for new ones of `key`.
    fn check_filters(
        &self,
        key: RequestKey,
        filters: RangeFilters,
    ) -> Result<RangeFilters, RequestError> {
        let new = filters.range_count();
        let others = self.namespaces.ranges_besides(key);
        if new > 0 && new + others > self.settings.max_tracks_filter_ranges {
            let reason = "too many filters for tracks here";
            let code = RequestErrorCode::CONFLICTING_FILTERS;
            return Err(RequestError::new(code, reason));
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
        let Some(subscriber) = self.namespaces.tracks_subscriber(key).cloned() else {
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
    pub(super) fn offer_track(&mut self, track_id: TrackId) {
        let Some(track) = self.tracks.get(&track_id) else {
            return;
        };
        let Some(forwarder) = &track.forwarder else {
            return;
        };
        let extensions = forwarder.extensions();
        let subscribers = self
            .namespaces
            .tracks_subscribers_of(&track.name, extensions);
        for (key, subscriber) in subscribers {
            self.offer(track_id, key, &subscriber);
        }
    }

    /// Our PUBLISH could not be sent, so the subscriber learns at least that there is such a track
    /// (9.19).
    pub(super) fn report_blocked(&mut self, session_id: SessionId, name: &FullTrackName) {
        let found = self
            .namespaces
            .suffix_for(session_id, &name.track_namespace);
        if let Some((key, suffix)) = found {
            let blocked = PublishBlocked::new(suffix, name.track_name.clone());
            self.peers
                .answer(key, ControlMessage::PublishBlocked(blocked));
        }
    }
}
