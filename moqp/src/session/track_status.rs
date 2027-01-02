//! TRACK_STATUS (9.13): one question, one answer, and nothing more.

use super::bidi_stream_control::{Request, Track, TrackSettings, check_our_tokens};
use super::request_stream::RequestStream;
use super::{MoQSession, api_error};
use crate::code::ResetStreamErrorCode;
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{ControlMessage, TrackStatus, TrackStatusOk};
use crate::property::TrackProperties;
use crate::stats::MoQStatsEvent;
use crate::{Error, Event, MoQPublishError, RequestId};

impl MoQSession {
    fn new_track_status(&self, track_status: &TrackStatus, stream: RequestStream) -> Request {
        Request::new(
            self.context.now(),
            FrameType::TrackStatus,
            track_status.full_track_name.clone(),
            stream,
            TrackSettings::without_data().with_properties(track_status.params.include_properties),
            Track::Status,
        )
    }

    pub(super) fn track_status(
        &mut self,
        request_id: RequestId,
        track_status: TrackStatus,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&track_status.params.auth_tokens)?;
        let request = self.new_track_status(&track_status, RequestStream::waiting());
        let frame = Frame::TrackStatus {
            request_id: self.requests.next_wire_id(),
            track_status,
        };
        let message = self.encode(StreamContext::None, frame)?;
        self.add_our_request(request_id, request, message);
        Ok(())
    }

    pub(super) fn on_track_status(
        &mut self,
        stream: RequestStream,
        wire_id: u64,
        track_status: TrackStatus,
    ) {
        if self.check_peer_tokens(&track_status.params.auth_tokens) {
            let request = self
                .new_track_status(&track_status, stream)
                .of_peer(wire_id);
            self.add_peer_request(request, ControlMessage::TrackStatus(track_status));
        }
    }

    pub(super) fn track_status_ok(
        &mut self,
        request_id: RequestId,
        mut ok: TrackStatusOk,
    ) -> Result<(), Error> {
        self.check_answer(request_id, FrameType::TrackStatus)?;
        self.answer_properties(request_id, &mut ok.track_properties)?;
        let message = self.encode_on_request(request_id, Frame::TrackStatusOk(ok))?;
        self.queue_on_request(request_id, message, true);
        self.stats(request_id, MoQStatsEvent::TrackStatus);
        self.end_track_status(request_id);
        Ok(())
    }

    /// The application gets the properties as they are. If there is a mandatory one that we
    /// do not know, it can still not subscribe.
    pub(super) fn on_track_status_ok(&mut self, request_id: RequestId, ok: TrackStatusOk) {
        if let Err(error) = TrackProperties::parse(&ok.track_properties) {
            return self.close_on(error);
        }
        self.stats(request_id, MoQStatsEvent::TrackStatus);
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::TrackStatusOk(ok),
        });
        self.finish_request_stream(request_id);
        self.end_track_status(request_id);
    }

    fn end_track_status(&mut self, request_id: RequestId) {
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
    }

    // --- PUBLISH_STATE_NOTIFY (9.10)

    /// Only informs the subscriber.
    pub(super) fn publish_state_notify(
        &mut self,
        request_id: RequestId,
        mut notify: crate::message::PublishStateNotify,
    ) -> Result<(), Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        let Track::Publisher(publisher) = &request.track else {
            return Err(api_error("only the publisher sends PUBLISH_STATE_NOTIFY"));
        };
        if !request.is_subscription() || !request.accepted || request.is_ending() {
            return Err(api_error("the subscription is not established"));
        }
        // It has to be there if we know it.
        notify.largest = notify.largest.max(publisher.largest);
        let message = self.encode_on_request(request_id, Frame::PublishStateNotify(notify))?;
        // It only informs, so the peer can do without it.
        if !request.stream.has_room_for(&self.context, &message) {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        self.queue_on_request(request_id, message, false);
        Ok(())
    }
}
