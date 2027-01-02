//! PUBLISH and our own SUBSCRIBE: the one subscription of a track to its publisher (7.3).

use std::time::Duration;

use moqp::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{
    ControlMessage, PublishDone, PublishOk, PublishRequest, RequestError, RequestUpdate,
    RequestUpdateOk, SubscribeOk,
};
use moqp::object::TrackItem;
use moqp::property::Extensions;
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqp::{Command, Error, MoQPublishError};

use super::peers::Request;
use super::tracks::{News, Released, is_final, to_downstream};
use super::{MoQRelay, PublisherPolicy, RequestKey, TimerId, TrackId, cancelled};
use crate::cache::Verdict;

/// For a PUBLISH that a publisher must have sent already.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(2);

impl MoQRelay {
    /// The track that gets new subscribers.
    pub(super) fn open_track(&mut self, name: &FullTrackName) -> TrackId {
        if let Some((track_id, _)) = self.tracks.named(name) {
            return track_id;
        }
        let track_id = TrackId(self.next_id());
        self.tracks.insert(track_id, name.clone());
        track_id
    }

    /// Asks the best publisher that has not failed yet. `false`: there is none.
    pub(super) fn subscribe_upstream(&mut self, track_id: TrackId) -> bool {
        let Some(track) = self.tracks.get(track_id) else {
            return false;
        };
        let Some(asks) = track.first_reader() else {
            return false;
        };
        let publishers = self.publishers_of(track.name(), asks);
        let mut publishers = publishers.into_iter();
        let Some(publisher) = publishers.find(|id| !track.has_failed(*id)) else {
            return false;
        };
        let request = track.subscribe_request();
        let what = Request::Upstream(track_id);
        let message = ControlMessage::Subscribe(request.clone());
        let request_id = self.peers.send_request(publisher, what, message);
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.set_subscribed((publisher, request_id), &request);
        }
        self.forget_refusal(track_id);
        true
    }

    /// Somebody publishes this namespace now. There may be SUBSCRIBEs that wait for it.
    pub(super) fn on_new_publisher(&mut self, namespace: &TrackNamespace) {
        for track_id in self.tracks.without_publisher(namespace) {
            self.subscribe_upstream(track_id);
        }
    }

    /// `largest` and `extensions`: what the publisher says about the track.
    fn establish(
        &mut self,
        track_id: TrackId,
        largest: Option<AbsoluteLocation>,
        extensions: Extensions,
    ) {
        if let Some(track) = self.tracks.get_mut(track_id) {
            if let Some(cache) = &mut self.cache {
                cache.end_live(track.name());
                cache.set_extensions(track.name(), &extensions);
            }
            track.establish(largest, extensions, self.settings.forwarder);
        }
    }

    pub(super) fn on_subscribe_ok(&mut self, key: RequestKey, ok: SubscribeOk) {
        let Some(Request::Upstream(track_id)) = self.peers.request(key).cloned() else {
            return;
        };
        self.establish(track_id, ok.largest, ok.extensions);
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.on_subscribed();
        }
        self.after_track(track_id);
    }

    /// The SUBSCRIBE has failed.
    pub(super) fn on_upstream_refused(
        &mut self,
        track_id: TrackId,
        key: RequestKey,
        error: RequestError,
    ) {
        let track = self.tracks.get_mut(track_id);
        if !track.is_some_and(|track| track.lose_upstream(key)) {
            return;
        }
        if self.subscribe_upstream(track_id) {
            return self.after_track(track_id);
        }
        if error.error_code == RequestErrorCode::DUPLICATE_SUBSCRIPTION {
            // Requests have streams of their own, so the PUBLISH may come later than this.
            if let Some(track) = self.tracks.get_mut(track_id) {
                track.set_refusal(error);
            }
            let at = self.now().checked_add(PUBLISH_TIMEOUT);
            self.timers.arm(TimerId::Refusal(track_id), at);
            return self.after_track(track_id);
        }
        self.end_refused_track(track_id, error);
    }

    /// There is a publisher.
    fn forget_refusal(&mut self, track_id: TrackId) {
        let track = self.tracks.get_mut(track_id);
        if track.and_then(|track| track.take_refusal()).is_some() {
            self.timers.arm(TimerId::Refusal(track_id), None);
        }
    }

    pub(super) fn on_refusal_timeout(&mut self, track_id: TrackId) {
        let track = self.tracks.get_mut(track_id);
        if let Some(error) = track.and_then(|track| track.take_refusal()) {
            self.end_refused_track(track_id, error);
        }
    }

    fn end_refused_track(&mut self, track_id: TrackId, mut error: RequestError) {
        error.reason_phrase = format!("the publisher has refused: {}", error.reason_phrase);
        let reason = error.reason_phrase.clone();
        let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, reason);
        self.end_track(track_id, done, error);
    }

    pub(super) fn on_publish(&mut self, key: RequestKey, request: PublishRequest) {
        let name = request.full_track_name;
        if !self.is_allowed(&name.track_namespace) {
            let reason = "this namespace may not be published here";
            let code = RequestErrorCode::UNAUTHORIZED;
            return self.peers.reject(key, code, reason);
        }
        if self.settings.publisher_policy == PublisherPolicy::FirstWins
            && let Some((_, track)) = self.tracks.named(&name)
            && track.publisher().is_some_and(|other| other != key.0)
        {
            let reason = "another session publishes this track";
            let code = RequestErrorCode::UNINTERESTED;
            return self.peers.reject(key, code, reason);
        }
        let track_id = self.open_track(&name);
        let proposed = request.params.forward.unwrap_or(true);
        let wants = self
            .namespaces
            .tracks_subscribers_of(&name, &request.extensions);
        let is_offered = wants
            .iter()
            .any(|((session_id, _), it)| *session_id != key.0 && it.forward);
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        let forward = proposed && (track.is_wanted() || is_offered);
        if let Some(old) = track.set_published(key, forward) {
            self.peers.remove_request(old);
            self.peers.command(old.0, cancelled(old.1));
        }
        let mut ok = PublishOk::default();
        if proposed && !forward {
            ok.params.forward = Some(false);
        }
        self.forget_refusal(track_id);
        self.peers.set_request(key, Request::Upstream(track_id));
        self.peers.answer(key, ControlMessage::PublishOk(ok));
        self.establish(track_id, request.largest, request.extensions);
        // First those who have asked for this track, so that they do not get it twice.
        self.serve_waiting(track_id);
        self.offer_track(track_id);
        self.after_track(track_id);
    }

    /// The publisher has ended the subscription, or is gone.
    pub(super) fn on_upstream_lost(&mut self, track_id: TrackId, key: RequestKey, reason: &str) {
        let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, reason);
        self.on_upstream_done(track_id, key, done);
    }

    fn on_upstream_done(&mut self, track_id: TrackId, key: RequestKey, done: PublishDone) {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        if !track.lose_upstream(key) {
            return;
        }
        if let Some(cache) = &mut self.cache {
            cache.end_live(track.name());
        }
        if !is_final(done.status_code) && self.subscribe_upstream(track_id) {
            if let Some(track) = self.tracks.get_mut(track_id) {
                track.change_source();
            }
            return self.after_track(track_id);
        }
        let error = RequestError::new(RequestErrorCode::DOES_NOT_EXIST, &*done.reason_phrase);
        self.end_track(track_id, to_downstream(done), error);
    }

    /// For the subscribers, the track ends when they have read what is there. Whoever has no
    /// answer yet gets the error.
    fn end_track(&mut self, track_id: TrackId, done: PublishDone, error: RequestError) {
        let now = self.now();
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        let unanswered = track.end(now, done);
        let name = track.name().clone();
        self.tracks.release_name(track_id);
        for key in unanswered.requests {
            self.timers
                .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
            self.peers.remove_request(key);
            let error = ControlMessage::RequestError(error.clone());
            self.peers.answer(key, error);
        }
        for update in unanswered.updates {
            // It changes nothing any more.
            let ok = ControlMessage::RequestUpdateOk(RequestUpdateOk::default());
            self.peers.answer(update, ok);
        }
        self.after_track(track_id);
        self.retry_live_fetches(&name);
    }

    /// The track breaks the rules, so nobody may use it any more (12.1).
    pub(super) fn on_malformed(&mut self, name: &FullTrackName, error: &MoQPublishError) {
        let code = ResetStreamErrorCode::MALFORMED_TRACK;
        if let Some(cache) = &mut self.cache {
            cache.remove_track(name);
        }
        self.reset_fetches(name, code);
        let Some((track_id, _)) = self.tracks.named(name) else {
            return;
        };
        let track = self.tracks.get_mut(track_id);
        if let Some(upstream) = track.and_then(|track| track.take_upstream()) {
            let (session_id, request_id) = upstream;
            let command = Command::Cancel {
                request_id,
                code: Some(code),
            };
            self.peers.remove_request(upstream);
            self.peers.command(session_id, command);
        }
        let reason = error.to_string();
        let done = PublishDone::new(PublishDoneStatusCode::MALFORMED_TRACK, &*reason);
        let error = RequestError::new(RequestErrorCode::MALFORMED_TRACK, reason);
        self.end_track(track_id, done, error);
    }

    // --- Updates

    /// Tells the publisher what has changed: whether anybody wants data, and new groups.
    pub(super) fn sync_upstream(&mut self, track_id: TrackId) {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        match track.poll_news() {
            None => {}
            Some(News::Cancel(key)) => {
                if let Some(cache) = &mut self.cache {
                    cache.end_live(track.name());
                }
                self.peers.remove_request(key);
                self.peers.command(key.0, cancelled(key.1));
            }
            Some(News::Update(key, params)) => {
                let is_resuming = params.forward == Some(true);
                let what = Request::UpstreamUpdate(track_id);
                let update = ControlMessage::RequestUpdate(RequestUpdate::new(key.1, params));
                let update_id = self.peers.send_request(key.0, what, update);
                track.set_updating(update_id, is_resuming);
            }
        }
    }

    pub(super) fn on_upstream_updated(&mut self, key: RequestKey, ok: Option<RequestUpdateOk>) {
        if let Some(Request::UpstreamUpdate(track)) = self.peers.remove_request(key) {
            self.on_update_answered(track, key, ok);
        }
    }

    /// Our own session has refused the update, so the publisher never hears of it, and what we
    /// want of the track does not count there. That is the end of `request`, too.
    pub(super) fn on_update_refused(
        &mut self,
        update: RequestKey,
        request: RequestKey,
        error: &Error,
    ) {
        let Some(Request::UpstreamUpdate(track)) = self.peers.remove_request(update) else {
            return;
        };
        if self.peers.request(request) == Some(&Request::Upstream(track)) {
            self.peers.remove_request(request);
            self.peers.command(request.0, cancelled(request.1));
            let reason = format!("the publisher cannot be asked for more: {error}");
            self.on_upstream_lost(track, request, &reason);
        }
    }

    /// `None`: it has failed. That is the end of the subscription, and PUBLISH_DONE follows.
    pub(super) fn on_update_answered(
        &mut self,
        track_id: TrackId,
        key: RequestKey,
        ok: Option<RequestUpdateOk>,
    ) {
        let track = self.tracks.get_mut(track_id);
        if let (Some(track), Some(ok)) = (track, ok)
            && let Some(released) = track.on_updated(key, &ok)
        {
            self.replay(track_id, released);
        }
    }

    // --- The data

    /// Whoever has waited becomes a subscriber, with the Largest Object that we know now. What it
    /// covers comes before that.
    fn replay(&mut self, track_id: TrackId, released: Released) {
        let Released { key, old, new } = released;
        self.replay_items(track_id, key, old);
        self.after_track(track_id);
        self.replay_items(track_id, key, new);
    }

    fn replay_items(&mut self, track_id: TrackId, key: RequestKey, items: Vec<TrackItem>) {
        for item in items {
            // It ends if the track turns out to be malformed.
            if self.peers.request(key) == Some(&Request::Upstream(track_id)) {
                self.on_live_item(track_id, key, item);
            }
        }
    }

    pub(super) fn on_live_item(&mut self, track_id: TrackId, key: RequestKey, item: TrackItem) {
        let now = self.now();
        if let TrackItem::PublishDone(done) = item {
            self.peers.remove_request(key);
            return self.on_upstream_done(track_id, key, done);
        }
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        if track.is_holding(key) {
            if let Some(released) = track.hold(item) {
                self.replay(track_id, released);
            }
            return;
        }
        let verdict = match &mut self.cache {
            Some(cache) => cache.write_live(track.name(), &item, now),
            None => Ok(Verdict::Forward),
        };
        let readers = match verdict.and_then(|verdict| track.write(key, item, verdict, now)) {
            Ok(readers) => readers,
            Err(error) => {
                let name = track.name().clone();
                return self.on_malformed(&name, &error);
            }
        };
        for ((session_id, request_id), data_stream_id) in readers {
            let command = Command::SubgroupComplete {
                request_id,
                data_stream_id,
                at: now,
            };
            self.peers.command(session_id, command);
        }
        self.mark_readers(track_id);
        self.arm_track(track_id);
        if self.fetches.is_any_waiting()
            && let Some(track) = self.tracks.get(track_id)
        {
            let name = track.name().clone();
            self.retry_live_fetches(&name);
        }
    }
}
