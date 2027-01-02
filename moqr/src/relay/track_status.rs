//! TRACK_STATUS: where a track is. We ask for it, too, when a FETCH needs to know.

use moqp::code::RequestErrorCode;
use moqp::message::{ControlMessage, RequestError, TrackStatus, TrackStatusOk};
use moqp::track::FullTrackName;

use super::peers::{Request, StatusFor};
use super::{MoQRelay, RequestKey, SessionId};

impl MoQRelay {
    pub(super) fn on_track_status(&mut self, key: RequestKey, request: TrackStatus) {
        if let Some((_, track)) = self.tracks.named(&request.full_track_name)
            && track.is_live()
            && let Some(extensions) = track.extensions()
        {
            let mut ok = TrackStatusOk::default();
            ok.largest = track.largest();
            ok.track_properties = extensions.clone();
            return self.peers.answer(key, ControlMessage::TrackStatusOk(ok));
        }
        self.peers.set_request(key, Request::TrackStatus);
        let status = StatusFor::Request(key);
        if !self.ask_status(&request.full_track_name, key.0, status) {
            self.peers.remove_request(key);
            let reason = "nobody publishes this track";
            let code = RequestErrorCode::DOES_NOT_EXIST;
            self.peers.reject(key, code, reason);
        }
    }

    pub(super) fn ask_status(
        &mut self,
        name: &FullTrackName,
        asks: SessionId,
        status: StatusFor,
    ) -> bool {
        let publishers = self.all_publishers_of(name, asks);
        let Some(publisher) = publishers.first() else {
            return false;
        };
        let request = ControlMessage::TrackStatus(TrackStatus::new(name.clone()));
        let what = Request::UpstreamStatus(status);
        self.peers.send_request(*publisher, what, request);
        true
    }

    /// Whoever has published just this track comes first.
    pub(super) fn all_publishers_of(
        &self,
        name: &FullTrackName,
        asks: SessionId,
    ) -> Vec<SessionId> {
        let track = self.tracks.named(name);
        let upstream = track.and_then(|(_, track)| track.upstream_key());
        let first = upstream.map(|(session_id, _)| session_id);
        let first = first.filter(|id| *id != asks && self.peers.is_usable(*id));
        let mut publishers = self.publishers_of(name, asks);
        publishers.retain(|id| Some(*id) != first);
        first.into_iter().chain(publishers).collect()
    }

    pub(super) fn on_track_status_answer(
        &mut self,
        key: RequestKey,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        if let Some(Request::UpstreamStatus(status)) = self.peers.remove_request(key) {
            self.on_status(status, key.0, answer);
        }
    }

    pub(super) fn on_status(
        &mut self,
        status: StatusFor,
        publisher: SessionId,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        match status {
            StatusFor::Request(request) => {
                if self.peers.remove_request(request) != Some(Request::TrackStatus) {
                    return; // It has gone.
                }
                let answer =
                    answer.map_or_else(ControlMessage::RequestError, ControlMessage::TrackStatusOk);
                self.peers.answer(request, answer);
            }
            StatusFor::Fetch(fetch) => self.on_fetch_status(fetch, publisher, answer),
        }
    }
}
