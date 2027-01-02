//! SUBSCRIBE, and all that its subscriber does afterwards (7.2 to 7.4).

use std::time::Duration;

use moqp::code::RequestErrorCode;
use moqp::message::{ControlMessage, SubscribeRequest};
use moqp::object::TrackItem;
use moqp::parameter::{FillParameters, RequestUpdateParameters};
use moqp::track::AbsoluteLocation;
use moqp::{Command, RequestId, TrackData};

use super::peers::{Reader, Request};
use super::tracks::{Read, Track, Waiting, WaitingUpdate, wants_data};
use super::{MoQRelay, RequestKey, TimerId, TrackId};
use crate::SubscriberId;

impl MoQRelay {
    pub(super) fn on_subscribe(&mut self, key: RequestKey, request: SubscribeRequest) {
        let track_id = self.open_track(&request.full_track_name);
        let timeout = request.params.rendezvous_timeout.unwrap_or_default();
        let timeout = timeout.min(self.settings.max_rendezvous_timeout);
        self.peers.set_request(key, Request::Waiting(track_id));
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.add_waiting(key, request);
            if track.upstream_key().is_none() && !self.subscribe_upstream(track_id) {
                self.wait_for_publisher(track_id, key, timeout);
            }
        }
        self.after_track(track_id);
    }

    /// Nobody publishes the track now.
    fn wait_for_publisher(&mut self, track_id: TrackId, key: RequestKey, timeout: Duration) {
        if timeout.is_zero() {
            if self.tracks.get(track_id).is_some_and(|it| it.is_refused()) {
                return; // There is a publisher, as for those who came before.
            }
            self.peers.remove_request(key);
            self.on_waiting_gone(track_id, key);
            let reason = "nobody publishes this track";
            let code = RequestErrorCode::DOES_NOT_EXIST;
            return self.peers.reject(key, code, reason);
        }
        let at = self.now().checked_add(timeout);
        self.timers
            .arm(TimerId::Rendezvous(track_id, key.0, key.1), at);
    }

    pub(super) fn on_rendezvous_timeout(&mut self, track_id: TrackId, key: RequestKey) {
        let track = self.tracks.get(track_id);
        if self.peers.request(key) == Some(&Request::Waiting(track_id))
            && track.is_some_and(|track| track.upstream_key().is_none())
        {
            self.peers.remove_request(key);
            self.on_waiting_gone(track_id, key);
            let reason = "nobody has published this track in time";
            self.peers.reject(key, RequestErrorCode::TIMEOUT, reason);
        }
    }

    pub(super) fn on_waiting_gone(&mut self, track_id: TrackId, key: RequestKey) {
        self.timers
            .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.remove_waiting(key);
        }
        self.after_track(track_id);
    }

    /// Answers those whose turn it is.
    pub(super) fn serve_waiting(&mut self, track_id: TrackId) {
        let track = self.tracks.get_mut(track_id);
        for Waiting { key, request } in track.map(Track::take_waiting).unwrap_or_default() {
            self.timers
                .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
            self.accept(track_id, key, &request);
        }
        let track = self.tracks.get_mut(track_id);
        for update in track.map(Track::take_waiting_updates).unwrap_or_default() {
            self.apply_update(track_id, &update);
        }
        if let Some(track) = self.tracks.get_mut(track_id) {
            for key in track.take_waiting_offers() {
                if let Some(subscriber) = self.namespaces.tracks_subscriber(key).cloned() {
                    self.offer(track_id, key, &subscriber);
                }
            }
        }
    }

    fn accept(&mut self, track_id: TrackId, key: RequestKey, request: &SubscribeRequest) {
        let track = self.tracks.get_mut(track_id);
        let Some(added) = track.and_then(|track| track.add_subscriber(key, request)) else {
            return;
        };
        let (id, ok) = match added {
            Ok(added) => added,
            Err(error) => {
                self.peers.remove_request(key);
                return self.peers.answer(key, ControlMessage::RequestError(error));
            }
        };
        let largest = ok.largest;
        self.peers
            .set_request(key, Request::Subscriber(track_id, id));
        self.peers.answer(key, ControlMessage::SubscribeOk(ok));
        if let Some(group) = request.params.new_group_request {
            self.request_new_group(track_id, group);
        }
        if let Some(fill) = &request.params.fill
            && wants_data(request)
        {
            self.start_fill(track_id, id, None, fill, largest);
        }
    }

    /// It does not want the track any more.
    pub(super) fn on_subscriber_gone(&mut self, track_id: TrackId, id: SubscriberId) {
        self.remove_fills(track_id, id);
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.remove_subscriber(id);
        }
        self.after_track(track_id);
    }

    pub(super) fn on_subscription_update(
        &mut self,
        key: RequestKey,
        track_id: TrackId,
        id: SubscriberId,
        params: RequestUpdateParameters,
    ) {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return;
        };
        if let Some(update) = track.hold_update(WaitingUpdate { key, id, params }) {
            self.apply_update(track_id, &update);
        }
        self.after_track(track_id);
    }

    fn apply_update(&mut self, track_id: TrackId, update: &WaitingUpdate) {
        let WaitingUpdate { key, id, params } = update;
        let track = self.tracks.get_mut(track_id);
        let Some(updated) = track.and_then(|track| track.update_subscriber(*id, params)) else {
            return;
        };
        let ok = match updated {
            Ok(ok) => ok,
            // The session ends the subscription then, and says so.
            Err(error) => {
                let error = ControlMessage::RequestError(error);
                return self.peers.answer(*key, error);
            }
        };
        let largest = ok.largest;
        self.peers.answer(*key, ControlMessage::RequestUpdateOk(ok));
        if let Some(group) = params.new_group_request {
            self.request_new_group(track_id, group);
        }
        if let Some(fill) = &params.fill {
            self.start_fill(track_id, *id, Some(key.1), fill, largest);
        }
    }

    fn start_fill(
        &mut self,
        track_id: TrackId,
        id: SubscriberId,
        update: Option<RequestId>,
        fill: &FillParameters,
        largest: Option<AbsoluteLocation>,
    ) {
        let track = self.tracks.get(track_id);
        let selected = track.and_then(|track| track.select_fill(id, fill, largest));
        if let Some((range, order)) = selected {
            self.fill(track_id, id, update, range, order, fill.fill_timeout);
        }
    }

    /// A stream of the subscription that is not one of the forwarder.
    pub(super) fn fill_ended(&mut self, track_id: TrackId, id: SubscriberId) {
        let track = self.tracks.get_mut(track_id);
        if let Some(session_id) = track.and_then(|track| track.end_fill(id)) {
            let reader = Reader::Subscriber(track_id, id);
            self.peers.mark_ready(session_id, reader);
        }
    }

    pub(super) fn request_new_group(&mut self, track_id: TrackId, group: u64) {
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.request_new_group(group);
        }
    }

    // --- The data

    pub(super) fn read_subscriber(
        &mut self,
        track_id: TrackId,
        id: SubscriberId,
    ) -> Option<TrackData> {
        let Read {
            key,
            item,
            completed_at,
        } = self.tracks.get_mut(track_id)?.read(id)?;
        if let TrackItem::PublishDone(_) = &item {
            self.peers.remove_request(key);
            self.after_track(track_id);
            return Some(TrackData::new(key.1, item));
        }
        if let (Some(at), Some(data_stream_id)) = (completed_at, item.data_stream_id()) {
            let command = Command::SubgroupComplete {
                request_id: key.1,
                data_stream_id,
                at,
            };
            self.peers.command(key.0, command);
        }
        self.arm_track(track_id);
        Some(TrackData::new(key.1, item))
    }

    // --- After every change

    /// Keeps the rest in line with what has changed: who reads, the timer, what the publisher
    /// knows, and whether anybody still needs the track.
    pub(super) fn after_track(&mut self, track_id: TrackId) {
        self.sync_upstream(track_id);
        self.serve_waiting(track_id);
        self.sync_upstream(track_id);
        self.mark_readers(track_id);
        self.arm_track(track_id);
        if self.tracks.remove_if_unused(track_id) {
            self.timers.arm(TimerId::Track(track_id), None);
            self.timers.arm(TimerId::Refusal(track_id), None);
        }
    }

    pub(super) fn mark_readers(&mut self, track_id: TrackId) {
        let track = self.tracks.get(track_id);
        for (id, session_id) in track.into_iter().flat_map(|track| track.subscribers()) {
            let reader = Reader::Subscriber(track_id, id);
            self.peers.mark_ready(session_id, reader);
        }
    }

    pub(super) fn arm_track(&mut self, track_id: TrackId) {
        let track = self.tracks.get(track_id);
        let at = track.and_then(|track| track.poll_timeout());
        self.timers.arm(TimerId::Track(track_id), at);
    }
}
