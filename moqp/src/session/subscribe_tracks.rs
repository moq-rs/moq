//! SUBSCRIBE_TRACKS and PUBLISH_SKIPPED (9.18, 9.19), from both sides. The tracks themselves
//! come as PUBLISHes, each of them a request of its own.

use super::bidi_stream_control::{TrackSettings, check_our_tokens};
use super::namespaces::join;
use super::{MoQSession, api_error};
use crate::codec::MoQControlCodec;
use crate::framer::{Frame, FrameType};
use crate::{
    ControlMessage, Error, Event, MoQStatsEvent, PublishBlocked, RangeFilters, RequestId, StreamId,
    SubscribeTracks, SubscribeTracksOk, SubscribeTracksParameters,
};

const KIND: FrameType = FrameType::SubscribeTracks;
const TOO_LONG: &str = "with its prefix, the name of the track is too long";

/// Only what counts for the PUBLISHes.
fn settings_for_tracks(
    params: &SubscribeTracksParameters,
    range_filters: RangeFilters,
) -> TrackSettings {
    TrackSettings::without_data()
        .with_range_filters(range_filters)
        .with_properties(params.include_properties)
}

impl MoQSession {
    // --- We subscribe

    pub(super) fn subscribe_tracks(
        &mut self,
        request_id: RequestId,
        subscribe_tracks: SubscribeTracks,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&subscribe_tracks.params.auth_tokens)?;
        let params = &subscribe_tracks.params;
        let none = RangeFilters::default();
        let range_filters =
            self.check_our_range_filters(&none, &params.range_filters, params.fill.as_ref())?;
        let settings = settings_for_tracks(params, range_filters);
        let prefix = subscribe_tracks.track_namespace_prefix.clone();
        self.check_our_prefix(KIND, &prefix, None)?;
        let frame = Frame::SubscribeTracks {
            request_id: self.next_request_id,
            subscribe_tracks,
        };
        self.send_namespace_request(request_id, KIND, prefix, settings, frame)
    }

    pub(super) fn on_subscribe_tracks_ok(&mut self, request_id: RequestId, ok: SubscribeTracksOk) {
        let success = MoQStatsEvent::SubscribeTracksSuccess;
        self.on_namespace_request_ok(request_id, ControlMessage::SubscribeTracksOk(ok), success);
    }

    pub(super) fn on_publish_blocked(&mut self, request_id: RequestId, blocked: PublishBlocked) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let prefix = &request.full_track_name.track_namespace;
        if join(prefix, &blocked.track_namespace_suffix, &blocked.track_name).is_none() {
            return self.violation(TOO_LONG);
        }
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::PublishBlocked(blocked),
        });
    }

    // --- The peer subscribes

    pub(super) fn on_subscribe_tracks(
        &mut self,
        stream_id: StreamId,
        wire_id: u64,
        codec: MoQControlCodec,
        fin: bool,
        subscribe_tracks: SubscribeTracks,
    ) {
        let params = &subscribe_tracks.params;
        if !self.check_peer_tokens(&params.auth_tokens) {
            return;
        }
        let prefix = subscribe_tracks.track_namespace_prefix.clone();
        let none = RangeFilters::default();
        let checked = self
            .check_peer_range_filters(&none, &params.range_filters, params.fill.as_ref())
            .and_then(|filters| {
                self.check_peer_prefix(KIND, &prefix, None)?;
                Ok(filters)
            });
        let range_filters = match checked {
            Ok(range_filters) => range_filters,
            Err(error) => return self.reject_request(stream_id, KIND, error, fin),
        };
        let settings = settings_for_tracks(params, range_filters);
        let message = ControlMessage::SubscribeTracks(subscribe_tracks);
        self.add_namespace_request(
            stream_id, wire_id, codec, fin, KIND, prefix, settings, message,
        );
    }

    pub(super) fn subscribe_tracks_ok(
        &mut self,
        request_id: RequestId,
        ok: SubscribeTracksOk,
    ) -> Result<(), Error> {
        let success = MoQStatsEvent::SubscribeTracksSuccess;
        self.accept_namespace_request(request_id, KIND, Frame::SubscribeTracksOk(ok), success)
    }

    /// The application must not send a PUBLISH of this track for this request any more.
    pub(super) fn publish_blocked(
        &mut self,
        request_id: RequestId,
        blocked: PublishBlocked,
    ) -> Result<(), Error> {
        let prefix = self.check_report(request_id, KIND)?;
        if join(prefix, &blocked.track_namespace_suffix, &blocked.track_name).is_none() {
            return Err(api_error(TOO_LONG));
        }
        let message = self.encode_on_request(request_id, Frame::PublishBlocked(blocked))?;
        self.queue_report(request_id, message);
        Ok(())
    }
}
