//! FETCH and FETCH_OK (9.11, 9.12), from both sides.
//!
//! A FETCH has an answer on its own stream and data on another one, and either of them
//! may end first. It is over when both are there.

use std::time::Instant;

use super::bidi_stream_control::{Request, Track, TrackSettings, check_our_tokens};
use super::fetch_stream::ExpectedFetch;
use super::track_publisher::{FetchResponse, TrackPublisher};
use super::{MoQSession, api_error};
use crate::codec::MoQControlCodec;
use crate::framer::{Frame, FrameType, StreamContext};
use crate::timers::TimerId;
use crate::{
    ControlMessage, DataStreamId, Error, Event, Fetch, FetchOk, LocationFilter, MoQStatsEvent,
    RangeFilters, RequestError, RequestErrorCode, RequestId, ResetStreamErrorCode, StreamId,
    SubscribeRange, TrackItem, to_subscribe_range,
};

/// A FETCH that we made.
#[derive(Debug, Default)]
pub(super) struct FetchReceiveState {
    /// At draft 18, it stands in for a fill of this subscription, which gets the data. The
    /// application knows nothing of the FETCH.
    pub(super) fill_of: Option<RequestId>,
    /// What to ask for if the peer does not know the subscription (any more) that this FETCH
    /// joins.
    pub(super) instead_of_joining: Option<Box<Fetch>>,
    pub(super) data: FetchData,
    /// Since when nothing but the data is missing.
    pub(super) waits_since: Option<Instant>,
}

/// The stream with the objects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum FetchData {
    #[default]
    NotBegun,
    Open(StreamId),
    Ended,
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
            MoQControlCodec::new(),
            TrackSettings::from_fetch(&fetch.params),
            Track::Fetch(FetchReceiveState::default()),
        );
        let group_order = fetch.params.group_order;
        let wire_id = self.next_request_id;
        let frame = Frame::Fetch {
            request_id: wire_id,
            fetch,
        };
        let message = self.encode(StreamContext::None, frame)?;
        self.expect_fetch(wire_id, ExpectedFetch::fetch(request_id, group_order));
        self.add_our_request(request_id, request, message);
        Ok(())
    }

    pub(super) fn on_fetch_ok(&mut self, request_id: RequestId, ok: FetchOk) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        // A joining FETCH begins with a whole group, so there we do not know.
        let is_fill = self.fill_of(request_id).is_some();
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
        let Some(request) = self.requests.get_mut(&request_id) else {
            return;
        };
        request.accepted = true;
        let latency = self.context.now().saturating_duration_since(request.since);
        self.stats(request_id, MoQStatsEvent::FetchSuccess);
        self.stats(request_id, MoQStatsEvent::FetchLatency(latency));
        if self.fill_of(request_id).is_none() {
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
        let name = self.fill_of(request_id).unwrap_or(request_id);
        self.stats_rejected(name, FrameType::Fetch, error.error_code);
        if let Some(subscription) = self.fill_of(request_id) {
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
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let is_unanswered = !request.accepted;
        if let Some(subscription) = self.fill_of(request_id) {
            return self.on_fill_fetch_failed(request_id, subscription, code);
        }
        if is_unanswered {
            self.drop_fetch_data(request_id, code);
            self.emit_request_error(request_id, code, reason);
        } else {
            self.reset_missing_data(request_id, code);
            self.reset_fetch_data(request_id, code);
        }
    }

    pub(super) fn fill_of(&self, request_id: RequestId) -> Option<RequestId> {
        match &self.requests.get(&request_id)?.track {
            Track::Fetch(fetch) => fetch.fill_of,
            _ => None,
        }
    }

    pub(super) fn fetch_state(&mut self, request_id: RequestId) -> Option<&mut FetchReceiveState> {
        match &mut self.requests.get_mut(&request_id)?.track {
            Track::Fetch(fetch) => Some(fetch),
            _ => None,
        }
    }

    /// The application waits for a stream that will not come, so it gets one that is reset
    /// at once.
    fn reset_missing_data(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let Some(fetch) = self.fetch_state(request_id) else {
            return;
        };
        if fetch.data == FetchData::NotBegun {
            fetch.data = FetchData::Ended;
            let data_stream_id = self.next_data_stream_id();
            self.deliver_failed(request_id, TrackItem::BeginFetch { data_stream_id }, code);
        }
    }

    /// REQUEST_ERROR may come when the stream is open already. It is an event, and the
    /// application sees events before data, so it is the end of the stream too.
    fn drop_fetch_data(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        if let Some(fetch) = self.fetch_state(request_id)
            && let FetchData::Open(stream_id) = std::mem::replace(&mut fetch.data, FetchData::Ended)
        {
            self.stop_data_stream(stream_id, code);
        }
        self.discard_data(request_id);
    }

    /// If it was open for the application.
    fn reset_fetch_data(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        if let Some(fetch) = self.fetch_state(request_id)
            && let FetchData::Open(stream_id) = fetch.data
        {
            fetch.data = FetchData::Ended;
            self.reset_receiver(stream_id, request_id, code);
            self.stop_data_stream(stream_id, code);
        }
    }

    /// The last item is on its way to the application.
    pub(super) fn on_fetch_data_ended(&mut self, request_id: RequestId) {
        if let Some(fetch) = self.fetch_state(request_id) {
            fetch.data = FetchData::Ended;
            self.check_fetch_received(request_id);
        }
    }

    /// Whether both the answer and the data are there. An update may still wait for its
    /// answer, as long as the publisher can send one.
    pub(super) fn check_fetch_received(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let Track::Fetch(fetch) = &request.track else {
            return;
        };
        // Nobody waits for the answer to a FETCH that only stands in for a fill.
        let is_answered = request.accepted || fetch.fill_of.is_some();
        let may_have_answers = !request.sent_updates.is_empty() && !request.receive_ended;
        if is_answered && fetch.data == FetchData::Ended && !may_have_answers {
            self.finish_request_stream(request_id);
            self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            self.check_for_close_on_drain();
        }
    }

    /// The publisher has nothing more to say. A stream that was reset may never show whose it
    /// was, so we do not wait for ever.
    pub(super) fn wait_for_fetch_data(&mut self, request_id: RequestId) {
        let now = self.context.now();
        if let Some(fetch) = self.fetch_state(request_id)
            && fetch.data == FetchData::NotBegun
        {
            fetch.waits_since = Some(now);
            let timeout = self.context.settings().publish_done_stream_count_timeout;
            self.arm(TimerId::FetchData(request_id), timeout);
        }
    }

    pub(super) fn on_fetch_data_timeout(&mut self, request_id: RequestId) {
        if let Some(fetch) = self.fetch_state(request_id)
            && fetch.data == FetchData::NotBegun
        {
            if let Some(since) = fetch.waits_since
                && let Some(more) = self.more_time(since)
            {
                return self.arm(TimerId::FetchData(request_id), more);
            }
            let reason = "the data did not come";
            self.on_request_failed(request_id, ResetStreamErrorCode::INTERNAL_ERROR, reason);
        }
    }

    // --- The peer fetches

    pub(super) fn on_fetch(
        &mut self,
        stream_id: StreamId,
        wire_id: u64,
        codec: MoQControlCodec,
        fin: bool,
        fetch: Fetch,
    ) {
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
            Err(error) => return self.reject_request(stream_id, FrameType::Fetch, error, fin),
        };
        let response = FetchResponse::new(
            fetch.params.group_order.unwrap_or_default(),
            absolute_range(filter),
        );
        let request = Request::new(
            self.context.now(),
            FrameType::Fetch,
            fetch.full_track_name.clone(),
            codec,
            TrackSettings::from_fetch(&fetch.params).with_range_filters(range_filters),
            Track::Publisher(TrackPublisher::for_fetch(response)),
        )
        .on_stream(stream_id, wire_id, fin);
        self.add_peer_request(stream_id, request, ControlMessage::Fetch(fetch));
    }

    pub(super) fn fetch_ok(&mut self, request_id: RequestId, mut ok: FetchOk) -> Result<(), Error> {
        self.check_answer(request_id, FrameType::Fetch)?;
        let properties = self.answer_properties(request_id, &mut ok.extensions)?;
        if let Some(publisher) = self.publisher(request_id)
            && let Some(FetchResponse {
                range: Some(range), ..
            }) = &publisher.fetch
            && (ok.end_location < range.start || ok.end_location > range.end)
        {
            return Err(api_error("the end is outside of what the FETCH asks for"));
        }
        let message = self.encode_on_request(request_id, Frame::FetchOk(ok))?;
        self.queue_on_request(request_id, message, false);
        if let Some(publisher) = self.publisher(request_id) {
            publisher.set_properties(&properties);
        }
        self.stats(request_id, MoQStatsEvent::FetchSuccess);
        self.accept(request_id);
        self.check_fetch_sent(request_id);
        Ok(())
    }

    /// Whether we have sent all that the subscriber waits for.
    pub(super) fn check_fetch_sent(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let Track::Publisher(publisher) = &request.track else {
            return;
        };
        let Some(fetch) = &publisher.fetch else {
            return;
        };
        if !request.accepted || !fetch.has_ended || !publisher.streams.is_empty() {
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

    pub(super) fn next_data_stream_id(&mut self) -> DataStreamId {
        let data_stream_id = DataStreamId::new(self.next_data_stream_id);
        self.next_data_stream_id += 1;
        data_stream_id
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
