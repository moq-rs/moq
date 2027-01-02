//! PUBLISH, its answer, and PUBLISH_DONE (9.8, 9.3, 9.9), from both sides.

use super::MoQSession;
use super::bidi_stream_control::{Request, Track, TrackSettings, check_our_tokens};
use super::namespaces::check_published_namespace;
use super::request_stream::RequestStream;
use super::request_update::check_new_group_request;
use super::track_publisher::TrackPublisher;
use super::track_receive_state::SubscribeTrackReceiveState;
use crate::code::{RequestErrorCode, ResetStreamErrorCode};
use crate::compat18::{
    allows_one_subscription_per_track, apply_publish_ok, check_publish_done, split_publish_ok,
};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{ControlMessage, PublishDone, PublishOk, PublishRequest, RequestError};
use crate::property::check_track;
use crate::property::{Extensions, TrackProperties};
use crate::stats::MoQStatsEvent;
use crate::timers::TimerId;
use crate::track::FullTrackName;
use crate::{Error, Event, RequestId};

impl MoQSession {
    // --- We publish

    pub(super) fn publish(
        &mut self,
        request_id: RequestId,
        mut publish: PublishRequest,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&publish.params.auth_tokens)?;
        check_published_namespace(&publish.full_track_name.track_namespace)?;
        if self.is_duplicate(&publish.full_track_name, true) {
            return Err(Error::NotSupported("a second subscription to a track"));
        }
        let properties = TrackProperties::try_from(&publish.extensions)?;
        let namespace = &publish.full_track_name.track_namespace;
        let (range_filters, include_properties) =
            self.filters_for_our_publish(namespace, &publish.extensions)?;
        if !include_properties {
            publish.extensions = Extensions::new();
        }
        let track_alias = self.send.next_track_alias();
        let largest = publish.largest;
        let request = Request::new(
            self.context.now(),
            FrameType::Publish,
            publish.full_track_name.clone(),
            RequestStream::waiting(),
            TrackSettings::from_publish(&publish.params, largest).with_range_filters(range_filters),
            Track::Publisher(TrackPublisher::new(track_alias, largest, &properties)),
        );
        let frame = Frame::Publish {
            request_id: self.requests.next_wire_id(),
            track_alias,
            publish,
        };
        let message = self.encode(StreamContext::None, frame)?;
        self.send.use_track_alias();
        self.add_our_request(request_id, request, message);
        self.stats(request_id, MoQStatsEvent::Publish);
        Ok(())
    }

    pub(super) fn on_publish_ok(&mut self, request_id: RequestId, mut ok: PublishOk) {
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        request.accepted = true;
        let latency = self.context.now().saturating_duration_since(request.since);
        let Track::Publisher(publisher) = &request.track else {
            return;
        };
        if publisher.publish_done.is_some() {
            return; // For the application, the request has ended.
        }
        apply_publish_ok(
            self.context.version(),
            &mut request.settings,
            &mut ok.params,
            publisher.largest,
        );
        self.stats(request_id, MoQStatsEvent::PublishSuccess);
        self.stats(request_id, MoQStatsEvent::PublishLatency(latency));
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::PublishOk(ok),
        });
        self.on_settings_changed(request_id);
        self.check_joining_fetches();
    }

    /// From the application. Goes out behind the last data stream.
    pub(super) fn publish_done(
        &mut self,
        request_id: RequestId,
        done: PublishDone,
    ) -> Result<(), Error> {
        check_publish_done(self.context.version(), done.status_code)?;
        self.set_publish_done(request_id, done);
        Ok(())
    }

    pub(super) fn set_publish_done(&mut self, request_id: RequestId, done: PublishDone) {
        self.stats(request_id, MoQStatsEvent::PublishDone(done.status_code));
        if let Some(request) = self.requests.get_mut(request_id)
            && let Track::Publisher(publisher) = &mut request.track
        {
            publisher.publish_done = Some(done);
        }
        self.send_publish_done(request_id);
    }

    /// Only when all data streams have ended, because it says how many there
    /// were.
    pub(super) fn send_publish_done(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let is_on_wire = request.stream.stream_id().is_some();
        let Track::Publisher(publisher) = &request.track else {
            return;
        };
        let Some(publish_done) = &publisher.publish_done else {
            return;
        };
        if self.send.has_streams(request_id) || request.stream.has_send_ended() {
            return;
        }
        let frame = Frame::PublishDone {
            stream_count: Some(self.send.stream_count(request_id)),
            publish_done: publish_done.clone(),
        };
        self.send_on_request(request_id, frame, true);
        // Before that, it still has to go out.
        if is_on_wire {
            self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            self.check_for_close_on_drain();
        }
    }

    // --- The peer publishes

    /// `Err(None)`: the session is closed.
    pub(super) fn check_track_properties(
        &mut self,
        extensions: &Extensions,
    ) -> Result<TrackProperties, Option<RequestError>> {
        match TrackProperties::parse(extensions) {
            Err(error) => {
                self.close_on(error);
                Err(None)
            }
            Ok(properties) => check_track(properties).map_err(Some),
        }
    }

    pub(super) fn on_publish(
        &mut self,
        stream: RequestStream,
        wire_id: u64,
        track_alias: u64,
        publish: PublishRequest,
    ) {
        if !self.check_peer_tokens(&publish.params.auth_tokens) {
            return;
        }
        if !self.check_alias(track_alias, &publish.full_track_name) {
            return;
        }
        let properties = match self.check_track_properties(&publish.extensions) {
            Ok(_) if self.is_duplicate_publish(&publish) => {
                let code = RequestErrorCode::DUPLICATE_SUBSCRIPTION;
                Err(RequestError::new(
                    code,
                    "there is a subscription to this track",
                ))
            }
            Ok(properties) => Ok(properties),
            Err(Some(error)) => Err(error),
            Err(None) => return,
        };
        let properties = match properties {
            Ok(properties) => properties,
            Err(error) => {
                self.receive
                    .end_alias(&self.context, &mut self.output, track_alias);
                return self.reject_request(stream, FrameType::Publish, error);
            }
        };
        let subscriber = SubscribeTrackReceiveState::new(publish.largest, &properties);
        let namespace = &publish.full_track_name.track_namespace;
        let settings = TrackSettings::from_publish(&publish.params, publish.largest);
        let settings = self.settings_for_peer_publish(settings, namespace, &publish.extensions);
        let request = Request::new(
            self.context.now(),
            FrameType::Publish,
            publish.full_track_name.clone(),
            stream,
            settings,
            Track::Subscriber(subscriber),
        )
        .of_peer(wire_id);
        let message = ControlMessage::Publish(publish);
        let request_id = self.add_peer_request(request, message);
        self.receive.set_properties(request_id, &properties);
        self.add_alias(request_id, track_alias);
    }

    /// A SUBSCRIBE of ours that has no answer yet does not count: it gives way
    /// when the application accepts the PUBLISH.
    fn is_duplicate_publish(&self, publish: &PublishRequest) -> bool {
        allows_one_subscription_per_track(self.context.version())
            && self.requests.iter().any(|(_, request)| {
                let is_waiting = request.is_ours && !request.accepted;
                request.is_subscription()
                    && !request.is_publisher()
                    && !request.is_ending()
                    && !is_waiting
                    && request.full_track_name == publish.full_track_name
            })
    }

    pub(super) fn publish_ok(&mut self, request_id: RequestId, ok: PublishOk) -> Result<(), Error> {
        self.check_answer(request_id, FrameType::Publish)?;
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        let filter = ok.params.filter;
        check_new_group_request(request, ok.params.new_group_request)?;
        let mut settings = request.settings.clone();
        let (params, update) = split_publish_ok(self.context.version(), &mut settings, ok.params)?;
        let full_track_name = request.full_track_name.clone();
        let frame = Frame::PublishOk(PublishOk {
            params,
            expires: ok.expires,
        });
        let message = self.encode_on_request(request_id, frame)?;
        if let Some(update) = &update {
            // Its mistakes have to be found before anything goes out.
            self.encode_on_request(
                request_id,
                Frame::RequestUpdate {
                    request_id: self.requests.next_wire_id(),
                    params: update.clone(),
                },
            )?;
        }

        self.give_way(&full_track_name);
        self.queue_on_request(request_id, message, false);
        if let Some(request) = self.requests.get_mut(request_id) {
            request.settings = settings;
            request.accepted = true;
        }
        self.on_selection_changed(request_id);
        self.note_filter(request_id, filter);
        self.stats(request_id, MoQStatsEvent::PublishOk);
        let send_ended = |request: &Request| request.stream.has_send_ended();
        if let Some(update) = update
            && !self.requests.get(request_id).is_some_and(send_ended)
        {
            self.send_request_update(request_id, None, update)?;
        }
        // The data that is here comes before a PUBLISH_DONE that is.
        if let Some(alias) = self.receive.alias_of(request_id) {
            self.release_alias(alias);
        }
        self.accept(request_id);
        Ok(())
    }

    /// Draft 18: our own SUBSCRIBE to the track has to end before we accept the
    /// PUBLISH (5.1). The peer refuses it anyway.
    fn give_way(&mut self, full_track_name: &FullTrackName) {
        if !allows_one_subscription_per_track(self.context.version()) {
            return;
        }
        let waiting = self.requests.iter().find(|(_, request)| {
            request.is_ours
                && request.is_subscription()
                && !request.is_publisher()
                && !request.accepted
                && request.full_track_name == *full_track_name
        });
        if let Some((request_id, _)) = waiting {
            let code = RequestErrorCode::DUPLICATE_SUBSCRIPTION;
            self.emit(Event::Control {
                request_id,
                message: RequestError::new(code, "we accepted a PUBLISH of this track").into(),
            });
            self.abandon_request(request_id, ResetStreamErrorCode::CANCELLED);
        }
    }

    pub(super) fn on_publish_done(
        &mut self,
        request_id: RequestId,
        stream_count: Option<u64>,
        publish_done: PublishDone,
    ) {
        let (now, limits) = (self.context.now(), *self.context.settings());
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        let timeouts = [
            request.settings.object_delivery_timeout,
            request.settings.subgroup_delivery_timeout,
        ];
        let Track::Subscriber(subscriber) = &mut request.track else {
            return;
        };
        subscriber.publish_done = Some(publish_done);
        subscriber.publish_done_at = Some(now);
        // Late objects may take as long as their delivery timeout.
        let wait = timeouts
            .into_iter()
            .flatten()
            .chain(subscriber.delivery_timeout)
            .max()
            .unwrap_or_default()
            .min(limits.max_publish_done_timeout)
            .max(limits.publish_done_stream_count_timeout);
        self.receive.set_stream_count(request_id, stream_count);
        self.arm(TimerId::PublishDoneStreamCount(request_id), wait);
        self.fail_sent_updates(request_id);
        self.finish_request_stream(request_id);
        self.check_publish_done(request_id);
    }

    pub(super) fn on_publish_done_timeout(&mut self, request_id: RequestId) {
        if let Some(subscriber) = self.requests.subscriber(request_id)
            && (!subscriber.fill_fetches.is_empty() || self.receive.misses_streams(request_id))
            && let Some(since) = subscriber.publish_done_at
            && let Some(more) = self.receive.more_time(&self.context, since)
        {
            return self.arm(TimerId::PublishDoneStreamCount(request_id), more);
        }
        self.receive.set_final(request_id);
        self.give_up_fill_fetches(request_id);
        self.check_publish_done(request_id);
    }

    /// Hands PUBLISH_DONE on when all data streams have ended.
    pub(super) fn check_publish_done(&mut self, request_id: RequestId) {
        let Some(subscriber) = self.requests.subscriber(request_id) else {
            return;
        };
        if !subscriber.fill_fetches.is_empty() || !self.receive.has_all_streams(request_id) {
            return;
        }
        let Some(publish_done) = subscriber.publish_done.take() else {
            return;
        };
        self.stats(
            request_id,
            MoQStatsEvent::PublishDone(publish_done.status_code),
        );
        let (context, output) = (&self.context, &mut self.output);
        self.receive
            .deliver_publish_done(context, output, request_id, publish_done);
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
    }
}
