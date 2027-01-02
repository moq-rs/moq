//! SUBSCRIBE and SUBSCRIBE_OK (9.6, 9.7), from both sides.

use super::bidi_stream_control::{Request, Track, TrackSettings, check_our_tokens};
use super::namespaces::{has_uri, names_a_track};
use super::request_stream::RequestStream;
use super::track_publisher::TrackPublisher;
use super::track_receive_state::SubscribeTrackReceiveState;
use super::{MoQSession, api_error};
use crate::code::{RequestErrorCode, ResetStreamErrorCode};
use crate::compat18::allows_one_subscription_per_track;
use crate::filter::{RangeFilters, to_subscribe_range};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{ControlMessage, RequestError, SubscribeOk, SubscribeRequest};
use crate::property::{Extensions, TrackProperties};
use crate::stats::MoQStatsEvent;
use crate::track::FullTrackName;
use crate::{Error, Event, RequestId, Role};

impl MoQSession {
    // --- We subscribe

    pub(super) fn subscribe(
        &mut self,
        request_id: RequestId,
        mut subscribe: SubscribeRequest,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&subscribe.params.auth_tokens)?;
        let params = &subscribe.params;
        let range_filters = self.check_our_range_filters(
            &RangeFilters::default(),
            &params.range_filters,
            params.fill.as_ref(),
        )?;
        if self.is_duplicate(&subscribe.full_track_name, false) {
            return Err(Error::NotSupported("a second subscription to a track"));
        }
        let settings = TrackSettings::from_subscribe(params, None)
            .with_range_filters(range_filters)
            .with_properties(params.include_properties);
        let filter = subscribe.params.filter;
        let fill = self.plan_fill(&mut subscribe)?;
        let request = Request::new(
            self.context.now(),
            FrameType::Subscribe,
            subscribe.full_track_name.clone(),
            RequestStream::waiting(),
            settings,
            Track::Subscriber(SubscribeTrackReceiveState::default()),
        );
        let wire_id = self.requests.next_wire_id();
        let frame = Frame::Subscribe {
            request_id: wire_id,
            subscribe,
        };
        let message = self.encode(StreamContext::None, frame)?;
        let joining = match &fill {
            Some(fill) => self.encode_joining_fetch(fill)?,
            None => None,
        };
        self.add_our_request(request_id, request, message);
        self.note_filter(request_id, filter);
        if let Some(fill) = fill {
            self.start_fill(request_id, wire_id, fill, joining);
        }
        Ok(())
    }

    /// At draft 18, whether there is a subscription to the track already with us
    /// in this role.
    pub(super) fn is_duplicate(&self, full_track_name: &FullTrackName, as_publisher: bool) -> bool {
        allows_one_subscription_per_track(self.context.version())
            && self.requests.iter().any(|(_, request)| {
                request.is_subscription()
                    && request.is_publisher() == as_publisher
                    && !request.is_ending()
                    && request.full_track_name == *full_track_name
            })
    }

    pub(super) fn on_subscribe_ok(&mut self, request_id: RequestId, alias: u64, ok: SubscribeOk) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let full_track_name = request.full_track_name.clone();
        if !self.check_alias(alias, &full_track_name) {
            return;
        }
        let properties = match self.check_track_properties(&ok.extensions) {
            Ok(properties) => properties,
            Err(Some(error)) => {
                // The publisher thinks that all is well, so it has to be told.
                self.receive
                    .end_alias(&self.context, &mut self.output, alias);
                self.stats_rejected(request_id, FrameType::Subscribe, error.error_code);
                self.emit(Event::Control {
                    request_id,
                    message: ControlMessage::RequestError(error),
                });
                return self.abandon_request(request_id, ResetStreamErrorCode::CANCELLED);
            }
            Err(None) => return,
        };
        self.add_alias(request_id, alias);
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        request.accepted = true;
        request.settings.range = to_subscribe_range(request.settings.filter, ok.largest);
        if let Track::Subscriber(subscriber) = &mut request.track {
            subscriber.accept(ok.largest, &properties);
        }
        let latency = self.context.now().saturating_duration_since(request.since);
        self.receive.set_properties(request_id, &properties);
        self.on_selection_changed(request_id);
        self.stats(request_id, MoQStatsEvent::SubscribeSuccess);
        self.stats(request_id, MoQStatsEvent::SubscribeLatency(latency));
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::SubscribeOk(ok),
        });
        self.release_alias(alias);
        self.release_fills(request_id);
    }

    // --- The peer subscribes

    pub(super) fn on_subscribe(
        &mut self,
        stream: RequestStream,
        wire_id: u64,
        subscribe: SubscribeRequest,
    ) {
        if !self.check_peer_tokens(&subscribe.params.auth_tokens) {
            return;
        }
        let params = &subscribe.params;
        let none = RangeFilters::default();
        let checked = self
            .check_peer_range_filters(&none, &params.range_filters, params.fill.as_ref())
            .and_then(|filters| {
                if self.is_duplicate(&subscribe.full_track_name, true) {
                    let code = RequestErrorCode::DUPLICATE_SUBSCRIPTION;
                    let reason = "there is a subscription to this track";
                    return Err(RequestError::new(code, reason));
                }
                Ok(filters)
            });
        let range_filters = match checked {
            Ok(range_filters) => range_filters,
            Err(error) => {
                return self.reject_request(stream, FrameType::Subscribe, error);
            }
        };
        let request = Request::new(
            self.context.now(),
            FrameType::Subscribe,
            subscribe.full_track_name.clone(),
            stream,
            TrackSettings::from_subscribe(params, None)
                .with_range_filters(range_filters)
                .with_properties(params.include_properties),
            Track::Publisher(TrackPublisher::unanswered(params.fill.clone())),
        )
        .of_peer(wire_id);
        self.add_peer_request(request, ControlMessage::Subscribe(subscribe));
    }

    pub(super) fn add_peer_request(
        &mut self,
        request: Request,
        message: ControlMessage,
    ) -> RequestId {
        let request_id = self.requests.name_peer_request();
        self.add_request(request_id, request);
        self.emit(Event::Control {
            request_id,
            message,
        });
        request_id
    }

    pub(super) fn subscribe_ok(
        &mut self,
        request_id: RequestId,
        mut ok: SubscribeOk,
    ) -> Result<(), Error> {
        self.check_answer(request_id, FrameType::Subscribe)?;
        let properties = self.answer_properties(request_id, &mut ok.extensions)?;
        let largest = ok.largest;
        let track_alias = self.send.next_track_alias();
        let frame = Frame::SubscribeOk {
            track_alias,
            subscribe_ok: ok,
        };
        let message = self.encode_on_request(request_id, frame)?;
        self.send.use_track_alias();
        self.queue_on_request(request_id, message, false);
        if let Some(request) = self.requests.get_mut(request_id) {
            let settings = &mut request.settings;
            settings.range = to_subscribe_range(settings.filter, largest);
            let wire_id = request.wire_id;
            let publisher = TrackPublisher::new(track_alias, largest, &properties);
            let old = std::mem::replace(&mut request.track, Track::Publisher(publisher));
            if let Track::Publisher(TrackPublisher {
                fill: Some(fill), ..
            }) = old
            {
                self.note_requested_fill(request_id, None, wire_id, &fill, largest);
            }
        }
        self.stats(request_id, MoQStatsEvent::SubscribeSuccess);
        self.accept(request_id);
        Ok(())
    }

    /// The properties of the track, for ourselves. The peer may have asked us to leave them out
    /// (9.20.21).
    pub(super) fn answer_properties(
        &self,
        request_id: RequestId,
        extensions: &mut Extensions,
    ) -> Result<TrackProperties, Error> {
        let properties = TrackProperties::try_from(&*extensions)?;
        let request = self.requests.get(request_id);
        if request.is_some_and(|request| !request.settings.include_properties) {
            *extensions = Extensions::new();
        }
        Ok(properties)
    }

    /// Reads what has waited for the answer.
    pub(super) fn accept(&mut self, request_id: RequestId) {
        if let Some(request) = self.requests.get_mut(request_id) {
            request.accepted = true;
            if let Some(stream_id) = request.stream.stream_id() {
                self.read_request_stream(stream_id, false);
            }
        }
        self.check_joining_fetches();
    }

    /// Whether the peer waits for this answer from us.
    pub(super) fn check_answer(&self, request_id: RequestId, kind: FrameType) -> Result<(), Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        if request.is_ours || request.accepted || request.request != kind {
            return Err(api_error("the answer does not fit its request"));
        }
        Ok(())
    }

    /// REQUEST_ERROR from the application, to a request or to an update.
    pub(super) fn request_error(
        &mut self,
        request_id: RequestId,
        error: RequestError,
    ) -> Result<(), Error> {
        if self.context.role() == Role::Client && has_uri(&error) {
            return Err(api_error("a client sends no URI in a REDIRECT"));
        }
        if self.requests.updated_by(request_id).is_some() {
            return self.answer_request_update(request_id, Err(error));
        }
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        let kind = request.request;
        self.check_answer(request_id, kind)?;
        if names_a_track(kind, &error) {
            return Err(api_error("a REDIRECT of a namespace names no track"));
        }
        let code = error.error_code;
        let message = self.encode_on_request(request_id, Frame::RequestError(error))?;
        self.queue_on_request(request_id, message, true);
        self.stats_rejected(request_id, kind, code);
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
        Ok(())
    }
}
