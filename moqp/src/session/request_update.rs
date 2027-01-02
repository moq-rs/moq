//! REQUEST_UPDATE and its answers (9.5), for every request but TRACK_STATUS.

use super::bidi_stream_control::{Request, Track, check_our_tokens, to_request_error};
use super::namespaces::check_requested_namespace;
use super::receive_streams::ExpectedFetch;
use super::{MoQSession, api_error};
use crate::code::{PublishDoneStatusCode, ResetStreamErrorCode, SessionCloseErrorCode};
use crate::compat18::{fills_are_fetches, has_max_request_updates};
use crate::filter::{LocationFilter, RangeFilters};
use crate::framer::Frame;
use crate::message::{ControlMessage, PublishDone, RequestError, RequestUpdate, RequestUpdateOk};
use crate::parameter::RequestUpdateParameters;
use crate::stats::MoQStatsEvent;
use crate::track::{AbsoluteLocation, TrackNamespace};
use crate::{Error, Event, MoQPublishError, RequestId};

/// We wait for the answer.
#[derive(Debug)]
pub(super) struct SentUpdate {
    /// `None`: the session sent it on its own, so nobody waits for the answer.
    pub(super) request_id: Option<RequestId>,
    params: RequestUpdateParameters,
    /// All that there are after it.
    pub(super) range_filters: RangeFilters,
}

impl SentUpdate {
    pub(super) fn prefix(&self) -> Option<&TrackNamespace> {
        self.params.track_namespace_prefix.as_ref()
    }

    /// What it asks for, and all range filters after it.
    pub(super) fn selection(&self) -> (Option<LocationFilter>, RangeFilters) {
        (self.params.filter, self.range_filters.clone())
    }
}

/// The peer waits for the answer. Answers go out in the order of the updates.
#[derive(Debug)]
pub(super) struct ReceivedUpdate {
    pub(super) request_id: RequestId,
    /// Its Request ID on the wire.
    wire_id: u64,
    params: RequestUpdateParameters,
    range_filters: RangeFilters,
    answer: Option<Result<RequestUpdateOk, RequestError>>,
}

impl ReceivedUpdate {
    pub(super) fn prefix(&self) -> Option<&TrackNamespace> {
        self.params.track_namespace_prefix.as_ref()
    }
}

/// 9.20.19: outside of SUBSCRIBE only if the track has DYNAMIC_GROUPS.
pub(super) fn check_new_group_request(request: &Request, group: Option<u64>) -> Result<(), Error> {
    if let Track::Subscriber(subscriber) = &request.track
        && group.is_some()
        && !subscriber.has_dynamic_groups
        // Otherwise, we do not know.
        && request.settings.include_properties
    {
        return Err(api_error("the track has no dynamic groups"));
    }
    Ok(())
}

impl MoQSession {
    // --- Updates that we send

    pub(super) fn request_update(
        &mut self,
        request_id: RequestId,
        update: RequestUpdate,
    ) -> Result<(), Error> {
        self.check_new_id(request_id)?;
        self.send_request_update(update.existing_request_id, Some(request_id), update.params)
    }

    /// `update_id`: how the application names it.
    pub(super) fn send_request_update(
        &mut self,
        request_id: RequestId,
        update_id: Option<RequestId>,
        params: RequestUpdateParameters,
    ) -> Result<(), Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        if !request.may_be_updated(true) {
            return Err(api_error("only the other side changes this request"));
        }
        if request.is_ending() {
            return Err(Error::UnknownId); // The last of it is on its way.
        }
        if !request.accepted || request.stream.has_send_ended() {
            return Err(api_error("the request is not established"));
        }
        // The peer's SETUP is there: it has sent the OK, or the request.
        if !self.requests.may_send_update(request) {
            return Err(api_error("too many updates wait for an answer"));
        }
        check_our_tokens(&params.auth_tokens)?;
        check_new_group_request(request, params.new_group_request)?;
        if params.fill.is_some() && fills_are_fetches(self.context.version()) {
            return Err(Error::NotSupported("a fill of a running subscription"));
        }
        let latest = request.sent_updates.back();
        let latest = latest.map_or(&request.settings.range_filters, |sent| &sent.range_filters);
        let range_filters =
            self.check_our_range_filters(latest, &params.range_filters, params.fill.as_ref())?;
        if let Some(prefix) = &params.track_namespace_prefix {
            self.check_our_prefix(request.request, prefix, Some(request_id))?;
        }
        let wire_id = self.requests.next_wire_id();
        let frame = Frame::RequestUpdate {
            request_id: self.requests.next_wire_id(),
            params: params.clone(),
        };
        let message = self.encode_on_request(request_id, frame)?;
        // One of the session itself is a part of its answer, and comes once.
        if update_id.is_some() && !request.stream.has_room_for(&self.context, &message) {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        self.requests.use_wire_id();
        if let Some(fill) = &params.fill {
            self.receive
                .expect_fetch(wire_id, ExpectedFetch::fill(request_id, update_id, fill));
        }
        self.queue_on_request(request_id, message, false);
        if let Some(update_id) = update_id {
            self.requests.add_update(update_id, request_id);
        }
        self.note_filter(request_id, params.filter);
        if let Some(request) = self.requests.get_mut(request_id) {
            request.sent_updates.push_back(SentUpdate {
                request_id: update_id,
                params,
                range_filters,
            });
        }
        self.on_selection_changed(request_id);
        Ok(())
    }

    fn next_sent_update(&mut self, request_id: RequestId) -> Option<SentUpdate> {
        let update = self
            .requests
            .get_mut(request_id)?
            .sent_updates
            .pop_front()?;
        if let Some(update_id) = update.request_id {
            self.requests.remove_update(update_id);
        }
        self.on_selection_changed(request_id);
        Some(update)
    }

    pub(super) fn on_request_update_ok(&mut self, request_id: RequestId, ok: RequestUpdateOk) {
        let Some(update) = self.next_sent_update(request_id) else {
            return self.violation("a REQUEST_OK without a REQUEST_UPDATE");
        };
        self.update_settings(
            request_id,
            &update.params,
            &update.range_filters,
            ok.largest,
        );
        if update.params.fill.is_some() {
            self.receive
                .forget_empty_fill(request_id, update.request_id, ok.largest);
        }
        if let Some(update_id) = update.request_id {
            self.emit_update_answer(request_id, update_id, ControlMessage::RequestUpdateOk(ok));
        }
        // A FETCH may have ended before.
        self.check_fetch_received(request_id);
    }

    /// The end of the subscription. The publisher says so with PUBLISH_DONE.
    pub(super) fn on_request_update_error(&mut self, request_id: RequestId, error: RequestError) {
        let Some(update) = self.next_sent_update(request_id) else {
            return self.violation("a REQUEST_ERROR without a request");
        };
        if let Some(update_id) = update.request_id {
            self.emit_update_answer(request_id, update_id, error.into());
        }
        self.end_after_failed_update(request_id);
    }

    /// No answer will come any more.
    pub(super) fn fail_sent_updates(&mut self, request_id: RequestId) {
        while let Some(update) = self.next_sent_update(request_id) {
            if let Some(update_id) = update.request_id {
                let code = to_request_error(ResetStreamErrorCode::CANCELLED);
                let error = RequestError::new(code, "the request has ended");
                self.emit_update_answer(request_id, update_id, error.into());
            }
        }
    }

    // --- Updates that we receive

    pub(super) fn on_request_update(
        &mut self,
        request_id: RequestId,
        wire_id: u64,
        params: RequestUpdateParameters,
    ) {
        if !self.check_peer_request_id(wire_id) || !self.check_peer_tokens(&params.auth_tokens) {
            return;
        }
        let update_id = self.requests.name_peer_request();
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let prefix = params.track_namespace_prefix.as_ref();
        let refused_prefix = prefix.and_then(|prefix| {
            check_requested_namespace(prefix)
                .and_then(|()| self.check_peer_prefix(request.request, prefix, Some(request_id)))
                .err()
        });
        let latest = request.received_updates.back();
        let latest = latest.map_or(&request.settings.range_filters, |last| &last.range_filters);
        let checked_filters =
            self.check_peer_range_filters(latest, &params.range_filters, params.fill.as_ref());
        if has_max_request_updates(self.context.version())
            && !self.requests.has_room_for_update(request)
        {
            return self.close_with(
                SessionCloseErrorCode::TOO_MANY_REQUEST_UPDATES,
                "too many updates wait for an answer",
            );
        }
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        if request.is_ending() {
            return; // PUBLISH_DONE will answer it.
        }
        let (range_filters, refused) = match checked_filters {
            Ok(range_filters) => (range_filters, refused_prefix),
            Err(error) => (RangeFilters::default(), Some(error)),
        };
        let is_refused = refused.is_some();
        request.received_updates.push_back(ReceivedUpdate {
            request_id: update_id,
            wire_id,
            params: params.clone(),
            range_filters,
            answer: refused.map(Err),
        });
        self.requests.add_update(update_id, request_id);
        self.stats(request_id, MoQStatsEvent::RequestUpdate);
        if is_refused {
            // Whoever has read this update also reads the next one.
            self.send_update_answers(request_id);
        } else {
            self.emit(Event::Control {
                request_id: update_id,
                message: ControlMessage::RequestUpdate(RequestUpdate::new(request_id, params)),
            });
        }
    }

    pub(super) fn answer_request_update(
        &mut self,
        update_id: RequestId,
        answer: Result<RequestUpdateOk, RequestError>,
    ) -> Result<(), Error> {
        let request_id = self
            .requests
            .updated_by(update_id)
            .ok_or(Error::UnknownId)?;
        // It may have to wait, but its mistakes are found now.
        let frame = match &answer {
            Ok(ok) => Frame::RequestUpdateOk(ok.clone()),
            Err(error) => Frame::RequestError(error.clone()),
        };
        self.encode_on_request(request_id, frame)?;
        let request = self.requests.get_mut(request_id);
        let update = request
            .and_then(|request| {
                let mut updates = request.received_updates.iter_mut();
                updates.find(|update| update.request_id == update_id)
            })
            .ok_or(api_error(
                "we have sent this update, so the peer answers it",
            ))?;
        if update.answer.is_some() {
            return Err(Error::UnknownId); // It is answered already.
        }
        update.answer = Some(answer);
        self.send_update_answers(request_id);
        // At draft 18, more of them may have waited for this.
        if let Some(request) = self.requests.get(request_id)
            && let Some(stream_id) = request.stream.stream_id()
        {
            self.read_request_stream(stream_id, false);
        }
        Ok(())
    }

    /// As many as are ready, in their order. The caller reads on.
    fn send_update_answers(&mut self, request_id: RequestId) {
        while let Some(request) = self.requests.get_mut(request_id)
            && let Some(update) = request.received_updates.front_mut()
            && let Some(answer) = update.answer.take()
        {
            let Some(update) = request.received_updates.pop_front() else {
                return;
            };
            let is_ok = answer.is_ok();
            let (update_id, wire_id) = (update.request_id, update.wire_id);
            let mut accepted = None;
            let frame = match answer {
                Ok(ok) => {
                    accepted = Some((update.params, update.range_filters, ok.largest));
                    Frame::RequestUpdateOk(ok)
                }
                Err(error) => Frame::RequestError(error),
            };
            self.requests.remove_update(update_id);
            self.send_on_request(request_id, frame, false);
            // We read on, because the peer may wait for that too. So it has to read our answers.
            if let Some(request) = self.requests.get(request_id)
                && request.is_ours
                && request.stream.is_too_far_behind(&self.context)
            {
                let code = ResetStreamErrorCode::TOO_FAR_BEHIND;
                self.on_request_failed(request_id, code, "the peer does not read our answers");
                break;
            }
            if let Some((params, range_filters, largest)) = accepted {
                self.update_settings(request_id, &params, &range_filters, largest);
                if let Some(fill) = &params.fill {
                    let known = self.requests.publisher(request_id).and_then(|p| p.largest);
                    let largest = largest.or(known);
                    self.note_requested_fill(request_id, Some(update_id), wire_id, fill, largest);
                }
            }
            if !is_ok {
                self.end_after_failed_update(request_id);
            }
        }
        self.check_joining_fetches();
        self.check_fetch_sent(request_id);
    }

    fn update_settings(
        &mut self,
        request_id: RequestId,
        params: &RequestUpdateParameters,
        range_filters: &RangeFilters,
        largest: Option<AbsoluteLocation>,
    ) {
        if let Some(prefix) = &params.track_namespace_prefix {
            self.set_prefix(request_id, prefix);
        }
        if let Some(request) = self.requests.get_mut(request_id) {
            let was_paused = !request.settings.forward;
            request.settings.update(params, range_filters, largest);
            if was_paused
                && request.settings.forward
                && let Track::Publisher(publisher) = &mut request.track
            {
                publisher.joining_location = largest.or(publisher.largest);
            }
            self.on_selection_changed(request_id);
            self.on_settings_changed(request_id);
        }
    }

    /// The publisher must end the request, whoever has sent the update. If it is about
    /// namespaces, the side that has got it must.
    fn end_after_failed_update(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        if !request.is_served_by_us() {
            return; // Its PUBLISH_DONE or its FIN is on the way.
        }
        let is_subscription = request.is_subscription();
        self.cancel_data_streams(request_id, ResetStreamErrorCode::CANCELLED);
        let is_ending = self
            .requests
            .get(request_id)
            .is_some_and(Request::is_ending);
        if !is_subscription {
            // The others have no PUBLISH_DONE. The reset of the data says it for a FETCH.
            if !is_ending {
                self.emit_cancel(request_id, ResetStreamErrorCode::CANCELLED);
            }
            self.finish_request_stream(request_id);
            self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            self.check_for_close_on_drain();
        } else if is_ending {
            self.send_publish_done(request_id);
        } else {
            let done = PublishDone::new(PublishDoneStatusCode::UPDATE_FAILED, "an update failed");
            self.set_publish_done(request_id, done);
            self.emit(Event::Cancel {
                request_id,
                code: Some(ResetStreamErrorCode::CANCELLED),
            });
        }
    }
}
