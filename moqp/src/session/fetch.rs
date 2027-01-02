//! FETCH and FETCH_OK (9.11, 9.12), from both sides.
//!
//! A FETCH has an answer on its own stream and data on another one, and either of them
//! may end first. It is over when both are there.

use std::time::Instant;

use super::bidi_stream_control::{Request, Track, TrackSettings, check_our_tokens};
use super::receive_streams::{ExpectedFetch, FetchData};
use super::request_stream::RequestStream;
use super::track_publisher::{FetchResponse, TrackPublisher};
use super::{MoQSession, api_error};
use crate::code::{RequestErrorCode, ResetStreamErrorCode};
use crate::filter::{LocationFilter, RangeFilters, SubscribeRange, to_subscribe_range};
use crate::framer::{Frame, FrameType, StreamContext};
use crate::message::{ControlMessage, Fetch, FetchOk, RequestError};
use crate::object::TrackItem;
use crate::stats::MoQStatsEvent;
use crate::timers::TimerId;
use crate::{Error, Event, RequestId};

/// A FETCH that we made.
#[derive(Debug, Default)]
pub(super) struct FetchReceiveState {
    /// At draft 18, it stands in for a fill of this subscription, which gets the data. The
    /// application knows nothing of the FETCH.
    pub(super) fill_of: Option<RequestId>,
    /// What to ask for if the peer does not know the subscription (any more) that this FETCH
    /// joins.
    pub(super) instead_of_joining: Option<Box<Fetch>>,
    /// Since when nothing but the data is missing.
    pub(super) waits_since: Option<Instant>,
}

/// What `filter` selects if that does not depend on what is published.
fn absolute_range(filter: LocationFilter) -> Option<SubscribeRange> {
    match filter {
        LocationFilter::NextObject | LocationFilter::RelativeStart(_) => None,
        filter => Some(to_subscribe_range(filter, None)),
    }
}

/// Whether a FETCH can have an answer other than INVALID_RANGE, whatever is published.
fn may_select(filter: LocationFilter) -> bool {
    match filter {
        // It would begin behind the Largest Object, and end there.
        LocationFilter::NextObject | LocationFilter::RelativeStart(0) => false,
        filter => absolute_range(filter).is_none_or(|range| range.start <= range.end),
    }
}

impl MoQSession {
    // --- We fetch

    pub(super) fn fetch(&mut self, request_id: RequestId, fetch: Fetch) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        // The publisher applies them. They cannot change, so there is nothing to do when the data
        // comes.
        let filters = &fetch.params.range_filters;
        self.check_our_range_filters(&RangeFilters::default(), filters, None)?;
        if !may_select(fetch.params.filter.unwrap_or(LocationFilter::None)) {
            return Err(api_error("the filter of this FETCH selects nothing"));
        }
        self.send_fetch(request_id, fetch)
    }

    fn send_fetch(&mut self, request_id: RequestId, fetch: Fetch) -> Result<(), Error> {
        check_our_tokens(&fetch.params.auth_tokens)?;
        let request = Request::new(
            self.context.now(),
            FrameType::Fetch,
            fetch.full_track_name.clone(),
            RequestStream::waiting(),
            TrackSettings::from_fetch(&fetch.params),
            Track::Fetch(FetchReceiveState::default()),
        );
        let group_order = fetch.params.group_order;
        let wire_id = self.requests.next_wire_id();
        let frame = Frame::Fetch {
            request_id: wire_id,
            fetch,
        };
        let message = self.encode(StreamContext::None, frame)?;
        self.receive
            .expect_fetch(wire_id, ExpectedFetch::fetch(request_id, group_order));
        self.add_our_request(request_id, request, message);
        Ok(())
    }

    pub(super) fn on_fetch_ok(&mut self, request_id: RequestId, ok: FetchOk) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        // A joining FETCH begins with a whole group, so there we do not know.
        let is_fill = self.requests.fill_of(request_id).is_some();
        let range = absolute_range(request.settings.filter).filter(|_| !is_fill);
        if range.is_some_and(|range| ok.end_location < range.start) {
            return self.violation("a FETCH_OK ends before the start of its FETCH");
        }
        match self.check_track_properties(&ok.extensions) {
            Ok(_) => {}
            Err(Some(error)) => {
                // The publisher thinks that all is well, so it has to be told.
                self.end_fetch_with_error(request_id, error);
                return self.abandon_request(request_id, ResetStreamErrorCode::CANCELLED);
            }
            Err(None) => return,
        }
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        request.accepted = true;
        let latency = self.context.now().saturating_duration_since(request.since);
        self.stats(request_id, MoQStatsEvent::FetchSuccess);
        self.stats(request_id, MoQStatsEvent::FetchLatency(latency));
        if self.requests.fill_of(request_id).is_none() {
            self.emit(Event::Control {
                request_id,
                message: ControlMessage::FetchOk(ok),
            });
        }
        self.check_fetch_received(request_id);
    }

    /// The peer refuses. Some of the data may have come already (3.2.4).
    pub(super) fn on_fetch_error(&mut self, request_id: RequestId, error: RequestError) {
        self.end_fetch_with_error(request_id, error);
        self.finish_request_stream(request_id);
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
    }

    fn end_fetch_with_error(&mut self, request_id: RequestId, error: RequestError) {
        let name = self.requests.fill_of(request_id).unwrap_or(request_id);
        self.stats_rejected(name, FrameType::Fetch, error.error_code);
        if let Some(subscription) = self.requests.fill_of(request_id) {
            return self.on_fill_fetch_error(request_id, subscription, error);
        }
        self.drop_fetch_data(request_id, to_reset_code(error.error_code));
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::RequestError(error),
        });
    }

    /// Part of `on_request_failed`: neither the answer nor the data will come.
    pub(super) fn end_fetch(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
        reason: &str,
    ) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let is_unanswered = !request.accepted;
        if let Some(subscription) = self.requests.fill_of(request_id) {
            return self.on_fill_fetch_failed(request_id, subscription, code);
        }
        if is_unanswered {
            self.drop_fetch_data(request_id, code);
            self.emit_request_error(request_id, code, reason);
        } else {
            self.reset_fetch_data(request_id, code);
        }
    }

    /// REQUEST_ERROR may come when the stream is open already. It is an event, and the
    /// application sees events before data, so it is the end of the stream too.
    fn drop_fetch_data(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let (context, output) = (&self.context, &mut self.output);
        if let Some(FetchData::Open(stream_id)) = self.receive.end_fetch(request_id) {
            self.receive
                .stop_data_stream(context, output, stream_id, code);
        }
        self.receive.discard_data(context, output, request_id);
    }

    /// If the application waits for a stream that will not come, it gets one that is reset at
    /// once.
    fn reset_fetch_data(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let (context, output) = (&self.context, &mut self.output);
        match self.receive.end_fetch(request_id) {
            Some(FetchData::NotBegun) => {
                let begin = |data_stream_id| TrackItem::BeginFetch { data_stream_id };
                self.receive
                    .deliver_failed(context, output, request_id, begin, code);
            }
            Some(FetchData::Open(stream_id)) => {
                self.receive
                    .reset_receiver(context, output, stream_id, request_id, code);
                self.receive
                    .stop_data_stream(context, output, stream_id, code);
            }
            Some(FetchData::Ended) | None => {}
        }
    }

    /// The last item is on its way to the application.
    pub(super) fn on_fetch_data_ended(&mut self, request_id: RequestId) {
        self.receive.end_fetch(request_id);
        self.check_fetch_received(request_id);
    }

    /// Whether both the answer and the data are there. An update may still wait for its
    /// answer, as long as the publisher can send one.
    pub(super) fn check_fetch_received(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let Track::Fetch(fetch) = &request.track else {
            return;
        };
        // Nobody waits for the answer to a FETCH that only stands in for a fill.
        let is_answered = request.accepted || fetch.fill_of.is_some();
        let has_data = self.receive.fetch(request_id) == Some(FetchData::Ended);
        let may_have_answers =
            !request.sent_updates.is_empty() && !request.stream.has_receive_ended();
        if is_answered && has_data && !may_have_answers {
            self.finish_request_stream(request_id);
            self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            self.check_for_close_on_drain();
        }
    }

    /// The publisher has nothing more to say. A stream that was reset may never show whose it
    /// was, so we do not wait for ever.
    pub(super) fn wait_for_fetch_data(&mut self, request_id: RequestId) {
        let now = self.context.now();
        if self.receive.fetch(request_id) == Some(FetchData::NotBegun)
            && let Some(fetch) = self.requests.fetch(request_id)
        {
            fetch.waits_since = Some(now);
            let timeout = self.context.settings().publish_done_stream_count_timeout;
            self.arm(TimerId::FetchData(request_id), timeout);
        }
    }

    pub(super) fn on_fetch_data_timeout(&mut self, request_id: RequestId) {
        if self.receive.fetch(request_id) == Some(FetchData::NotBegun)
            && let Some(fetch) = self.requests.fetch(request_id)
        {
            if let Some(since) = fetch.waits_since
                && let Some(more) = self.receive.more_time(&self.context, since)
            {
                return self.arm(TimerId::FetchData(request_id), more);
            }
            let reason = "the data did not come";
            self.on_request_failed(request_id, ResetStreamErrorCode::INTERNAL_ERROR, reason);
        }
    }

    // --- The peer fetches

    pub(super) fn on_fetch(&mut self, stream: RequestStream, wire_id: u64, fetch: Fetch) {
        if !self.check_peer_tokens(&fetch.params.auth_tokens) {
            return;
        }
        let filter = fetch.params.filter.unwrap_or(LocationFilter::None);
        let none = RangeFilters::default();
        let checked = self
            .check_peer_range_filters(&none, &fetch.params.range_filters, None)
            .and_then(|filters| {
                if !may_select(filter) {
                    let code = RequestErrorCode::INVALID_RANGE;
                    return Err(RequestError::new(code, "the range is empty"));
                }
                Ok(filters)
            });
        let range_filters = match checked {
            Ok(range_filters) => range_filters,
            Err(error) => return self.reject_request(stream, FrameType::Fetch, error),
        };
        let response = FetchResponse::new(
            fetch.params.group_order.unwrap_or_default(),
            absolute_range(filter),
        );
        let request = Request::new(
            self.context.now(),
            FrameType::Fetch,
            fetch.full_track_name.clone(),
            stream,
            TrackSettings::from_fetch(&fetch.params).with_range_filters(range_filters),
            Track::Publisher(TrackPublisher::for_fetch(response)),
        )
        .of_peer(wire_id);
        self.add_peer_request(request, ControlMessage::Fetch(fetch));
    }

    pub(super) fn fetch_ok(&mut self, request_id: RequestId, mut ok: FetchOk) -> Result<(), Error> {
        self.check_answer(request_id, FrameType::Fetch)?;
        let properties = self.answer_properties(request_id, &mut ok.extensions)?;
        if let Some(publisher) = self.requests.publisher(request_id)
            && let Some(FetchResponse {
                range: Some(range), ..
            }) = &publisher.fetch
            && (ok.end_location < range.start || ok.end_location > range.end)
        {
            return Err(api_error("the end is outside of what the FETCH asks for"));
        }
        let message = self.encode_on_request(request_id, Frame::FetchOk(ok))?;
        self.queue_on_request(request_id, message, false);
        if let Some(publisher) = self.requests.publisher(request_id) {
            publisher.set_properties(&properties);
        }
        self.stats(request_id, MoQStatsEvent::FetchSuccess);
        self.accept(request_id);
        self.check_fetch_sent(request_id);
        Ok(())
    }

    /// Whether we have sent all that the subscriber waits for.
    pub(super) fn check_fetch_sent(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let Track::Publisher(publisher) = &request.track else {
            return;
        };
        let Some(fetch) = &publisher.fetch else {
            return;
        };
        if !request.accepted || !fetch.has_ended || self.send.has_streams(request_id) {
            return;
        }
        if let Some(code) = fetch.reset {
            // The stream with the data may have gone without its header, and then the
            // subscriber cannot know what was reset.
            self.abandon_request(request_id, code);
        } else {
            // Updates that wait for an answer do not matter any more.
            self.finish_request_stream(request_id);
            self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            self.check_for_close_on_drain();
        }
    }
}

/// The code that says the same for a stream.
pub(super) fn to_reset_code(code: RequestErrorCode) -> ResetStreamErrorCode {
    match code {
        RequestErrorCode::GOING_AWAY => ResetStreamErrorCode::GOING_AWAY,
        RequestErrorCode::EXPIRED_AUTH_TOKEN => ResetStreamErrorCode::EXPIRED_AUTH_TOKEN,
        RequestErrorCode::EXCESSIVE_LOAD => ResetStreamErrorCode::EXCESSIVE_LOAD,
        RequestErrorCode::MALFORMED_TRACK => ResetStreamErrorCode::MALFORMED_TRACK,
        _ => ResetStreamErrorCode::INTERNAL_ERROR,
    }
}
