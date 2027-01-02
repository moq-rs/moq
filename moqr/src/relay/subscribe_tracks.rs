//! SUBSCRIBE_TRACKS: who wants every track below a prefix, and gets a PUBLISH for each (7.5).

use moqp::code::RequestErrorCode;
use moqp::filter::RangeFilters;
use moqp::message::{
    ControlMessage, PublishBlocked, PublishOk, RequestError, RequestUpdateOk, SubscribeTracks,
    SubscribeTracksOk,
};
use moqp::parameter::RequestUpdateParameters;
use moqp::track::FullTrackName;

use super::namespaces::TracksSubscriber;
use super::peers::Request;
use super::tracks::Track;
use super::{MoQRelay, RequestKey, SessionId, TrackId, cancelled};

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

    /// The tracks that are there already, but not those that were offered before the update: it
    /// may have declined them.
    fn offer_all(&mut self, key: RequestKey, old: Option<&TracksSubscriber>) {
        let Some(subscriber) = self.namespaces.tracks_subscriber(key).cloned() else {
            return;
        };
        let is_new = |track: &Track| !old.is_some_and(|old| selects(old, track));
        let tracks = self
            .tracks
            .named_where(|it| selects(&subscriber, it) && is_new(it));
        for track_id in tracks {
            self.offer(track_id, key, &subscriber);
            self.after_track(track_id);
        }
    }

    /// A new PUBLISH, for all who want it. The caller has to call `after_track`.
    pub(super) fn offer_track(&mut self, track_id: TrackId) {
        let Some(track) = self.tracks.get(track_id) else {
            return;
        };
        let Some(extensions) = track.extensions() else {
            return;
        };
        let name = track.name();
        for (key, subscriber) in self.namespaces.tracks_subscribers_of(name, extensions) {
            self.offer(track_id, key, &subscriber);
        }
    }

    pub(super) fn offer(
        &mut self,
        track_id: TrackId,
        for_request: RequestKey,
        subscriber: &TracksSubscriber,
    ) {
        let session_id = for_request.0;
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        if !self.peers.is_usable(session_id) || !selects(subscriber, track) {
            return;
        }
        if let Some((id, request)) = track.offer(for_request, subscriber.forward) {
            let what = Request::Subscriber(track_id, id);
            let message = ControlMessage::Publish(request);
            let request_id = self.peers.send_request(session_id, what, message);
            track.set_offered(id, (session_id, request_id));
        }
    }

    /// Its SUBSCRIBE_TRACKS has ended.
    pub(super) fn remove_offers(&mut self, key: RequestKey) {
        for track_id in self.tracks.remove_offers(key) {
            self.after_track(track_id);
        }
    }

    pub(super) fn on_publish_ok(&mut self, key: RequestKey, ok: PublishOk) {
        let Some(Request::Subscriber(track_id, id)) = self.peers.request(key).cloned() else {
            return;
        };
        let track = self.tracks.get_mut(track_id);
        let Some(result) = track.and_then(|track| track.publish_ok(id, &ok)) else {
            return;
        };
        if result.is_err() {
            self.peers.command(key.0, cancelled(key.1));
            return self.on_request_gone(key.0, key.1);
        }
        if let Some(group) = ok.params.new_group_request {
            self.request_new_group(track_id, group);
        }
        self.after_track(track_id);
    }

    pub(super) fn on_offer_failed(&mut self, key: RequestKey, name: &FullTrackName) {
        self.on_request_gone(key.0, key.1);
        self.report_blocked(key.0, name);
    }

    /// Our PUBLISH could not be sent, so the subscriber learns at least that there is such a track
    /// (9.19).
    fn report_blocked(&mut self, session_id: SessionId, name: &FullTrackName) {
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

fn selects(subscriber: &TracksSubscriber, track: &Track) -> bool {
    let extensions = track.extensions();
    extensions.is_some_and(|extensions| subscriber.selects(track.name(), extensions))
}
