//! Requests that are open, and the bidirectional stream of each (6.4.2).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::fetch::{FetchData, FetchReceiveState};
use super::namespaces::{Namespaces, has_uri, names_a_track};
use super::request_update::{ReceivedUpdate, SentUpdate};
use super::track_publisher::TrackPublisher;
use super::track_receive_state::{PausedData, SubscribeTrackReceiveState};
use super::{MoQSession, api_error};
use crate::codec::MoQControlCodec;
use crate::compat18::{fin_cancels, has_max_request_updates};
use crate::delivery_timer::DeliveryTimeouts;
use crate::framer::{Frame, FrameType, StreamContext, parse_frame};
use crate::timers::TimerId;
use crate::{
    AbsoluteLocation, AuthToken, ControlMessage, Direction, Error, Event, FetchParameters,
    FullTrackName, GroupOrder, LocationFilter, PublishDone, PublishDoneStatusCode,
    PublishOkParameters, PublishParameters, RangeFilters, RequestError, RequestErrorCode,
    RequestId, RequestUpdateParameters, ResetStreamErrorCode, Role, SendPriority,
    SessionCloseErrorCode, StreamId, SubscribeParameters, SubscribeRange, TrackNamespace,
    TransportAction, to_subscribe_range,
};

/// Bytes of messages that wait until we have answered what came before them.
/// The largest message fits.
pub(crate) const MAX_UNREAD_REQUEST_BYTES: usize = 128 << 10;

/// 9.20.7.
const DEFAULT_SUBSCRIBER_PRIORITY: u8 = 128;

/// Any request, until both sides are done with it.
#[derive(Debug)]
pub(super) struct Request {
    pub(super) request: FrameType,
    /// We made it.
    pub(super) is_ours: bool,
    /// Its Request ID on the wire.
    pub(super) wire_id: u64,
    /// Of a request about namespaces: the namespace or the prefix, and no name.
    pub(super) full_track_name: FullTrackName,
    /// `None`: it waits for credit, with `unsent`.
    pub(super) stream_id: Option<StreamId>,
    unsent: Vec<(Bytes, bool)>,
    /// Bytes of our messages, and how many of them the transport has accepted.
    handed: u64,
    pub(super) written: u64,
    pub(super) codec: MoQControlCodec,
    /// The OK was sent or received.
    pub(super) accepted: bool,
    /// Our half has ended, by FIN or by a reset.
    pub(super) send_ended: bool,
    /// The peer's half has.
    pub(super) receive_ended: bool,
    /// We stopped reading it.
    paused: bool,
    pub(super) goaway_sent: bool,
    pub(super) goaway_received: bool,
    pub(super) sent_updates: VecDeque<SentUpdate>,
    pub(super) received_updates: VecDeque<ReceivedUpdate>,
    pub(super) settings: TrackSettings,
    pub(super) track: Track,
    pub(super) since: Instant,
}

/// What we do for a request.
#[derive(Debug)]
pub(super) enum Track {
    /// We send the data of a subscription, or of a FETCH.
    Publisher(TrackPublisher),
    /// We get the data of a subscription.
    Subscriber(SubscribeTrackReceiveState),
    /// We get the data of a FETCH.
    Fetch(FetchReceiveState),
    /// TRACK_STATUS: there is no data.
    Status,
    /// PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS.
    Namespaces(Namespaces),
}

impl Request {
    pub(super) fn new(
        now: Instant,
        request: FrameType,
        full_track_name: FullTrackName,
        codec: MoQControlCodec,
        settings: TrackSettings,
        track: Track,
    ) -> Self {
        Self {
            request,
            is_ours: false,
            wire_id: 0,
            full_track_name,
            stream_id: None,
            unsent: Vec::new(),
            handed: 0,
            written: 0,
            codec,
            accepted: false,
            send_ended: false,
            receive_ended: false,
            paused: false,
            goaway_sent: false,
            goaway_received: false,
            sent_updates: VecDeque::new(),
            received_updates: VecDeque::new(),
            settings,
            track,
            since: now,
        }
    }

    /// The peer opened this stream.
    pub(super) fn on_stream(mut self, stream_id: StreamId, wire_id: u64, ended: bool) -> Self {
        self.stream_id = Some(stream_id);
        self.wire_id = wire_id;
        self.receive_ended = ended;
        self
    }

    pub(super) fn is_publisher(&self) -> bool {
        match self.track {
            Track::Publisher(_) => true,
            Track::Subscriber(_) | Track::Fetch(_) => false,
            Track::Status => !self.is_ours,
            Track::Namespaces(_) => self.is_ours == (self.request == FrameType::PublishNamespace),
        }
    }

    /// We are the side that ends it in good order, and that the other side can only stop.
    pub(super) fn is_served_by_us(&self) -> bool {
        match self.track {
            Track::Namespaces(_) => !self.is_ours,
            _ => self.is_publisher(),
        }
    }

    /// Whoever has made the request may change it, and so may the subscriber of a PUBLISH.
    pub(super) fn may_be_updated(&self, by_us: bool) -> bool {
        let by_subscriber = self.is_subscription() && by_us != self.is_publisher();
        !matches!(self.track, Track::Status) && (by_us == self.is_ours || by_subscriber)
    }

    /// Those that it has, or may get from an update.
    pub(super) fn prefixes(&self) -> impl Iterator<Item = &TrackNamespace> {
        let sent = self.sent_updates.iter().map(SentUpdate::prefix);
        let received = self.received_updates.iter().map(ReceivedUpdate::prefix);
        let current = &self.full_track_name.track_namespace;
        std::iter::once(current).chain(sent.chain(received).flatten())
    }

    pub(super) fn unwritten(&self) -> u64 {
        self.handed.saturating_sub(self.written)
    }

    pub(super) fn is_subscription(&self) -> bool {
        matches!(self.request, FrameType::Subscribe | FrameType::Publish)
    }

    /// The application has seen or said the last of it, but the session has not.
    pub(super) fn has_ended_for_application(&self) -> bool {
        match &self.track {
            Track::Publisher(_) => self.is_ending(),
            Track::Fetch(fetch) => self.accepted && fetch.data == FetchData::Ended,
            Track::Subscriber(_) | Track::Status | Track::Namespaces(_) => false,
        }
    }

    /// The publisher has said that it is done, or we have.
    pub(super) fn is_ending(&self) -> bool {
        match &self.track {
            Track::Publisher(publisher) => match &publisher.fetch {
                Some(fetch) => self.accepted && fetch.has_ended,
                None => publisher.publish_done.is_some(),
            },
            Track::Subscriber(subscriber) => subscriber.publish_done.is_some(),
            Track::Fetch(_) | Track::Status | Track::Namespaces(_) => false,
        }
    }
}

/// How the subscriber wants the track, as far as we know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackSettings {
    pub(crate) filter: LocationFilter,
    /// What `filter` selects.
    pub(crate) range: SubscribeRange,
    /// Of a SUBSCRIBE_TRACKS: those for its tracks, too.
    pub(crate) range_filters: RangeFilters,
    /// Of a PUBLISH for us: the publisher may have others, so `range_filters` do not count.
    pub(crate) has_unknown_filters: bool,
    pub(crate) forward: bool,
    pub(crate) priority: u8,
    /// `None`: the order of the track.
    pub(crate) group_order: Option<GroupOrder>,
    pub(crate) object_delivery_timeout: Option<Duration>,
    pub(crate) subgroup_delivery_timeout: Option<Duration>,
    /// Whether the answer, or the PUBLISH, has the properties of the track.
    pub(crate) include_properties: bool,
}

macro_rules! from_params {
    ($name:ident, $type:ty) => {
        pub(crate) fn $name(params: &$type, largest: Option<AbsoluteLocation>) -> Self {
            let filter = params.filter.unwrap_or(LocationFilter::None);
            Self {
                filter,
                range: to_subscribe_range(filter, largest),
                range_filters: RangeFilters::default(), // The caller has checked them.
                has_unknown_filters: false,
                forward: params.forward.unwrap_or(true),
                priority: params.priority.unwrap_or(DEFAULT_SUBSCRIBER_PRIORITY),
                group_order: params.group_order,
                object_delivery_timeout: params.object_delivery_timeout,
                subgroup_delivery_timeout: params.subgroup_delivery_timeout,
                include_properties: true,
            }
        }
    };
}

impl TrackSettings {
    from_params!(from_subscribe, SubscribeParameters);
    from_params!(from_publish, PublishParameters);
    from_params!(from_publish_ok, PublishOkParameters);

    pub(super) fn from_fetch(params: &FetchParameters) -> Self {
        let filter = params.filter.unwrap_or(LocationFilter::None);
        Self {
            filter,
            range: to_subscribe_range(filter, None),
            range_filters: RangeFilters::default(),
            has_unknown_filters: false,
            forward: true,
            priority: params.priority.unwrap_or(DEFAULT_SUBSCRIBER_PRIORITY),
            group_order: params.group_order,
            object_delivery_timeout: None,
            subgroup_delivery_timeout: None,
            include_properties: params.include_properties.unwrap_or(true),
        }
    }

    /// Of a request that has none.
    pub(super) fn without_data() -> Self {
        Self::from_fetch(&FetchParameters::default())
    }

    pub(super) fn with_range_filters(mut self, range_filters: RangeFilters) -> Self {
        self.range_filters = range_filters;
        self
    }

    /// `None`: they are there.
    pub(super) fn with_properties(mut self, include_properties: Option<bool>) -> Self {
        self.include_properties = include_properties.unwrap_or(true);
        self
    }

    /// As the subscriber sets them.
    pub(super) fn timeouts(&self) -> DeliveryTimeouts {
        DeliveryTimeouts {
            object: self.object_delivery_timeout,
            subgroup: self.subgroup_delivery_timeout,
        }
    }

    /// What is absent stays as it is. `range_filters`: all that there are after the update.
    pub(super) fn update(
        &mut self,
        params: &RequestUpdateParameters,
        range_filters: &RangeFilters,
        largest: Option<AbsoluteLocation>,
    ) {
        if let Some(filter) = params.filter {
            self.filter = filter;
            self.range = to_subscribe_range(filter, largest);
        }
        self.range_filters.clone_from(range_filters);
        self.forward = params.forward.unwrap_or(self.forward);
        self.priority = params.priority.unwrap_or(self.priority);
        self.object_delivery_timeout = params
            .object_delivery_timeout
            .or(self.object_delivery_timeout);
        self.subgroup_delivery_timeout = params
            .subgroup_delivery_timeout
            .or(self.subgroup_delivery_timeout);
    }
}

/// We have no cache for tokens, and neither do we know that of the peer.
pub(super) fn check_our_tokens(tokens: &[AuthToken]) -> Result<(), Error> {
    let by_value = |token: &AuthToken| matches!(token, AuthToken::UseValue { .. });
    if tokens.iter().all(by_value) {
        Ok(())
    } else {
        Err(Error::NotSupported("aliases for tokens are not built yet"))
    }
}

/// The request error that says the same.
fn to_request_error(code: ResetStreamErrorCode) -> RequestErrorCode {
    match code {
        ResetStreamErrorCode::GOING_AWAY => RequestErrorCode::GOING_AWAY,
        ResetStreamErrorCode::EXPIRED_AUTH_TOKEN => RequestErrorCode::EXPIRED_AUTH_TOKEN,
        ResetStreamErrorCode::EXCESSIVE_LOAD => RequestErrorCode::EXCESSIVE_LOAD,
        ResetStreamErrorCode::MALFORMED_TRACK => RequestErrorCode::MALFORMED_TRACK,
        _ => RequestErrorCode::INTERNAL_ERROR,
    }
}

fn to_publish_done(code: ResetStreamErrorCode) -> PublishDoneStatusCode {
    match code {
        ResetStreamErrorCode::GOING_AWAY => PublishDoneStatusCode::GOING_AWAY,
        ResetStreamErrorCode::TOO_FAR_BEHIND => PublishDoneStatusCode::TOO_FAR_BEHIND,
        ResetStreamErrorCode::EXCESSIVE_LOAD => PublishDoneStatusCode::EXCESSIVE_LOAD,
        ResetStreamErrorCode::MALFORMED_TRACK => PublishDoneStatusCode::MALFORMED_TRACK,
        _ => PublishDoneStatusCode::INTERNAL_ERROR,
    }
}

impl MoQSession {
    // --- Requests that we make

    /// Every request and every update takes a new name.
    pub(super) fn check_new_id(&self, request_id: RequestId) -> Result<(), Error> {
        if !matches!(request_id, RequestId::Local(_)) {
            return Err(api_error("our own requests have a `RequestId::Local`"));
        }
        if self.requests.contains_key(&request_id)
            || self.updates.contains_key(&request_id)
            || self.paused_requests.contains_key(&request_id)
        {
            return Err(Error::IdInUse);
        }
        Ok(())
    }

    pub(super) fn check_new_request(&self, request_id: RequestId) -> Result<(), Error> {
        if self.control.is_draining() || self.control.has_received_goaway() {
            return Err(Error::Draining);
        }
        self.check_new_id(request_id)
    }

    /// Our next Request ID on the wire. `frame` must have been encoded with it.
    pub(super) fn use_request_id(&mut self) {
        self.next_request_id += 2;
    }

    pub(super) fn add_our_request(
        &mut self,
        request_id: RequestId,
        mut request: Request,
        frame: Bytes,
    ) {
        request.is_ours = true;
        request.wire_id = self.next_request_id;
        self.use_request_id();
        self.requests.insert(request_id, request);
        self.waiting_requests.push_back(request_id);
        self.queue_on_request(request_id, frame, false);
        self.open_request_streams();
    }

    /// As far as there is credit. The control stream goes first.
    pub(super) fn open_request_streams(&mut self) {
        while self.control.is_open()
            && !self.waiting_requests.is_empty()
            && let Some(stream_id) = self.credit.open_bidi()
        {
            let request_id = self.waiting_requests.pop_front();
            let Some(request_id) = request_id else {
                break;
            };
            let Some(request) = self.requests.get_mut(&request_id) else {
                continue;
            };
            request.stream_id = Some(stream_id);
            let unsent = std::mem::take(&mut request.unsent);
            self.request_streams.insert(stream_id, request_id);
            self.act(TransportAction::CreateBidiStream {
                stream_id,
                priority: SendPriority::Request,
            });
            let mut ended = false;
            for (message, fin) in unsent {
                ended |= fin;
                self.send_message(stream_id, message, fin);
            }
            if ended {
                self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
            }
            // Data does not go before its request.
            for data_stream_id in self.data_stream_ids(request_id) {
                self.wait_for_credit(request_id, data_stream_id);
            }
        }
        self.open_waiting_streams();
        self.check_for_close_on_drain();
    }

    // --- Messages to the peer

    /// `update`: a REQUEST_OK answers an update.
    fn context(request: &Request, update: bool) -> StreamContext {
        StreamContext::Request {
            request: request.request,
            update,
        }
    }

    pub(super) fn encode_on_request(
        &self,
        request_id: RequestId,
        frame: Frame,
    ) -> Result<Bytes, Error> {
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        let update = matches!(frame, Frame::RequestUpdateOk(_));
        self.encode(Self::context(request, update), frame)
    }

    pub(super) fn queue_on_request(&mut self, request_id: RequestId, message: Bytes, fin: bool) {
        let Some(request) = self.requests.get_mut(&request_id) else {
            return;
        };
        if request.send_ended {
            return; // The peer has stopped listening, or PUBLISH_DONE was the end.
        }
        request.send_ended |= fin;
        request.handed += message.len() as u64;
        match request.stream_id {
            Some(stream_id) => self.send_message(stream_id, message, fin),
            None => request.unsent.push((message, fin)),
        }
    }

    /// For messages of our own making, which always fit.
    pub(super) fn send_on_request(&mut self, request_id: RequestId, frame: Frame, fin: bool) {
        match self.encode_on_request(request_id, frame) {
            Ok(message) => self.queue_on_request(request_id, message, fin),
            Err(_) => self.close_with(SessionCloseErrorCode::INTERNAL_ERROR, "encoding failed"),
        }
    }

    /// We have nothing more to say.
    pub(super) fn finish_request_stream(&mut self, request_id: RequestId) {
        if let Some(request) = self.requests.get_mut(&request_id)
            && !request.send_ended
            && let Some(stream_id) = request.stream_id
        {
            request.send_ended = true;
            self.act(TransportAction::WriteStreamData {
                stream_id,
                data: Bytes::new(),
                fin: true,
            });
            self.track_egress(stream_id, None);
        }
    }

    // --- Messages from the peer

    /// What follows a request waits until we have accepted it, and at draft 18
    /// also while too many updates have no answer yet.
    fn may_read(&self, request: &Request) -> bool {
        let has_room = || request.received_updates.len() < self.max_request_updates;
        (request.is_ours || request.accepted)
            && (has_max_request_updates(self.context.version()) || has_room())
    }

    pub(super) fn read_request_stream(&mut self, stream_id: StreamId, fin: bool) {
        let mut fin = fin;
        // What a message does may end the request.
        while let Some(&request_id) = self.request_streams.get(&stream_id)
            && let Some(request) = self.requests.get(&request_id)
        {
            let may_read = self.may_read(request);
            let Some(request) = self.requests.get_mut(&request_id) else {
                return;
            };
            request.receive_ended |= std::mem::take(&mut fin);
            let ended = request.receive_ended;
            let pause = !may_read && request.codec.buffered() >= MAX_UNREAD_REQUEST_BYTES;
            if ended
                && !request.is_ours
                && !may_read
                && fin_cancels(self.context.version(), request.request)
            {
                return self.on_namespace_request_finished(request_id);
            }
            if request.paused != pause && (pause || may_read) && !ended {
                request.paused = pause;
                self.act(TransportAction::SetReadable {
                    stream_id,
                    enabled: !pause,
                });
            }
            if !may_read {
                return;
            }
            let Some(request) = self.requests.get_mut(&request_id) else {
                return;
            };
            let (raw, message) = match request.codec.poll_encoded_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) if !ended => return,
                Ok(None) if request.codec.buffered() > 0 => {
                    return self.violation("a stream ends inside a message");
                }
                Ok(None) => return self.on_request_fin(request_id),
                Err(error) => return self.close_on(error),
            };
            // A REQUEST_OK answers the request itself only once.
            let update = request.accepted;
            let context = Self::context(request, update);
            self.emit_frame(Direction::Received, stream_id, &message);
            match parse_frame(self.context.version(), context, &raw) {
                Ok(frame) => self.on_request_frame(request_id, frame),
                Err(error) => return self.close_on(error),
            }
        }
    }

    fn on_request_frame(&mut self, request_id: RequestId, frame: Frame) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let is_ours = request.is_ours;
        let is_publisher = request.is_publisher();
        let is_subscription = request.is_subscription();
        let accepted = request.accepted;
        if !is_publisher && request.is_ending() {
            return self.violation("a message after PUBLISH_DONE");
        }
        match frame {
            Frame::SubscribeOk {
                track_alias,
                subscribe_ok,
            } if is_ours && !is_publisher && is_subscription && !accepted => {
                self.on_subscribe_ok(request_id, track_alias, subscribe_ok);
            }
            Frame::PublishOk(ok) if is_ours && is_publisher && !accepted => {
                self.on_publish_ok(request_id, ok);
            }
            Frame::FetchOk(ok) if is_ours && request.request == FrameType::Fetch && !accepted => {
                self.on_fetch_ok(request_id, ok);
            }
            // The codec has checked that these fit the request.
            Frame::TrackStatusOk(ok) if is_ours => self.on_track_status_ok(request_id, ok),
            Frame::PublishNamespaceOk(ok) if is_ours => {
                self.on_publish_namespace_ok(request_id, ok);
            }
            Frame::SubscribeNamespaceOk(ok) if is_ours => {
                self.on_subscribe_namespace_ok(request_id, ok);
            }
            Frame::SubscribeTracksOk(ok) if is_ours => {
                self.on_subscribe_tracks_ok(request_id, ok);
            }
            Frame::Namespace(namespace)
                if is_ours && accepted && request.request == FrameType::SubscribeNamespace =>
            {
                self.on_namespace(request_id, namespace);
            }
            Frame::NamespaceDone(done)
                if is_ours && accepted && request.request == FrameType::SubscribeNamespace =>
            {
                self.on_namespace_done(request_id, done);
            }
            Frame::PublishBlocked(blocked)
                if is_ours && accepted && request.request == FrameType::SubscribeTracks =>
            {
                self.on_publish_blocked(request_id, blocked);
            }
            Frame::RequestError(error) if names_a_track(request.request, &error) => {
                self.violation("a REDIRECT of a namespace names a track");
            }
            Frame::RequestError(error)
                if self.context.role() == Role::Server && has_uri(&error) =>
            {
                self.violation("a client sends no URI in a REDIRECT");
            }
            Frame::RequestError(error) if is_ours && !accepted => {
                self.on_request_rejected(request_id, error);
            }
            Frame::RequestUpdateOk(ok) => self.on_request_update_ok(request_id, ok),
            Frame::RequestError(error) => self.on_request_update_error(request_id, error),
            // Whoever made the request may change it, and so may the subscriber.
            Frame::RequestUpdate {
                request_id: wire_id,
                params,
            } if accepted && request.may_be_updated(false) => {
                self.on_request_update(request_id, wire_id, params);
            }
            Frame::PublishDone {
                stream_count,
                publish_done,
            } if !is_publisher && is_subscription && accepted => {
                self.on_publish_done(request_id, stream_count, publish_done);
            }
            // It only informs, as the draft says.
            Frame::PublishStateNotify(notify) if !is_publisher && is_subscription && accepted => {
                self.emit(Event::Control {
                    request_id,
                    message: ControlMessage::PublishStateNotify(notify),
                });
            }
            Frame::Goaway { goaway, .. } => self.on_request_goaway(request_id, goaway),
            _ => self.violation("this message does not fit its request"),
        }
    }

    /// All messages of the peer were read, and no more will come.
    fn on_request_fin(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let is_complete = match request.track {
            // The subscriber only owes an answer to a PUBLISH.
            Track::Publisher(_) => request.accepted || !request.is_ours,
            Track::Subscriber(_) => request.is_ending(),
            Track::Fetch(_) => request.accepted,
            Track::Status => !request.is_ours,
            // Whoever serves it has nothing more to report.
            Track::Namespaces(_) if request.is_ours && request.accepted => {
                return self.on_namespace_request_finished(request_id);
            }
            Track::Namespaces(_)
                if !request.is_ours && fin_cancels(self.context.version(), request.request) =>
            {
                return self.on_namespace_request_finished(request_id);
            }
            Track::Namespaces(_) => !request.is_ours,
        };
        if is_complete {
            // Updates that have no answer will not get one.
            self.check_fetch_received(request_id);
            self.wait_for_fetch_data(request_id);
        } else {
            let reason = "the stream ended too early";
            self.on_request_failed(request_id, ResetStreamErrorCode::INTERNAL_ERROR, reason);
        }
    }

    pub(super) fn on_request_reset(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let Some(request) = self.requests.get_mut(&request_id) else {
            return;
        };
        request.receive_ended = true;
        // After PUBLISH_DONE, nothing is missing on this stream.
        if request.is_publisher() || !request.is_ending() {
            self.stats_ended(request_id, false);
            self.on_request_failed(request_id, code, "the peer reset the request");
        }
    }

    /// A subscriber that does not want to go on. A publisher that ends a
    /// subscription in this way also resets its own half, or sends a
    /// PUBLISH_DONE that may still be under way, so there we only stop writing.
    pub(super) fn on_request_stop_sending(
        &mut self,
        request_id: RequestId,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) {
        self.on_write_complete(stream_id);
        let Some(request) = self.requests.get_mut(&request_id) else {
            return;
        };
        if !std::mem::replace(&mut request.send_ended, true) {
            self.act(TransportAction::ResetStream { stream_id, code });
        }
        if let Some(request) = self.requests.get(&request_id)
            && request.is_served_by_us()
        {
            self.stats_ended(request_id, false);
            self.on_request_failed(request_id, code, "the peer cancelled the request");
        }
    }

    // --- The end of a request

    /// The application does not want it any more.
    pub(super) fn cancel(
        &mut self,
        request_id: RequestId,
        code: Option<ResetStreamErrorCode>,
    ) -> Result<(), Error> {
        if !self.requests.contains_key(&request_id)
            && self.paused_requests.contains_key(&request_id)
        {
            // It has ended, but the application has not seen that.
            self.discard_data(request_id);
            return Ok(());
        }
        let request = self.requests.get(&request_id).ok_or(Error::UnknownId)?;
        let Some(code) = code else {
            return self.finish_namespace_request(request_id);
        };
        if request.is_publisher() && request.is_ending() {
            return Err(Error::UnknownId); // It has ended for the application.
        }
        self.stats_ended(request_id, true);
        self.discard_data(request_id);
        self.abandon_request(request_id, code);
        Ok(())
    }

    /// Ends both halves without a message, and forgets the request.
    pub(super) fn abandon_request(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        if let Some(stream_id) = request.stream_id {
            let (send_ended, receive_ended) = (request.send_ended, request.receive_ended);
            if !send_ended {
                self.act(TransportAction::ResetStream { stream_id, code });
            }
            if !receive_ended {
                self.act(TransportAction::StopSending { stream_id, code });
            }
        }
        self.remove_request(request_id, code);
        self.check_for_close_on_drain();
    }

    /// The request is over, but not in the way that it should be. Tells the
    /// application so, exactly once.
    pub(super) fn on_request_failed(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
        reason: &str,
    ) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let is_unanswered = request.is_ours && !request.accepted;
        if let Track::Fetch(_) = request.track {
            self.end_fetch(request_id, code, reason);
        } else if request.is_publisher() {
            self.cancel_data_streams(request_id, code);
            // For a FETCH with an answer, the end of its stream is the end.
            if self
                .requests
                .get(&request_id)
                .is_some_and(Request::is_ending)
            {
                // The application has had the last word already, or knows.
            } else if is_unanswered {
                self.emit_request_error(request_id, code, reason);
            } else {
                self.emit_cancel(request_id, code);
            }
        } else if is_unanswered {
            self.emit_request_error(request_id, code, reason);
        } else if request.accepted && request.is_subscription() {
            let publish_done = PublishDone::new(to_publish_done(code), reason);
            self.end_subscription(request_id, code, publish_done);
        } else {
            self.emit_cancel(request_id, code);
        }
        self.abandon_request(request_id, code);
    }

    /// The peer did not accept our request.
    fn on_request_rejected(&mut self, request_id: RequestId, error: RequestError) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let (kind, is_ending) = (request.request, request.is_ending());
        if let Track::Fetch(_) = request.track {
            return self.on_fetch_error(request_id, error);
        }
        self.stats_rejected(request_id, kind, error.error_code);
        self.cancel_data_streams(request_id, ResetStreamErrorCode::CANCELLED);
        // After PUBLISH_DONE, the application does not wait for an answer.
        if !is_ending {
            self.emit(Event::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            });
        }
        self.finish_request_stream(request_id);
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
    }

    pub(super) fn emit_request_error(
        &mut self,
        request_id: RequestId,
        code: ResetStreamErrorCode,
        reason: &str,
    ) {
        let error = RequestError::new(to_request_error(code), reason);
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::RequestError(error),
        });
    }

    pub(super) fn emit_cancel(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        let code = Some(code);
        self.emit(Event::Cancel { request_id, code });
    }

    /// Forgets it and all that belongs to it. `code` is for data streams that
    /// are still open. The caller has told the application and the peer.
    pub(super) fn remove_request(&mut self, request_id: RequestId, code: ResetStreamErrorCode) {
        self.output.cancel(TimerId::Goaway(Some(request_id)));
        self.fail_sent_updates(request_id);
        self.stop_receiving(request_id, code);
        self.drop_data_streams(request_id, code);
        let Some(request) = self.requests.remove(&request_id) else {
            return;
        };
        for update in request.received_updates {
            self.updates.remove(&update.request_id);
        }
        // Its end was an event, not data.
        let paused = self.paused_requests.get(&request_id);
        if paused.is_some_and(PausedData::is_empty) {
            self.paused_requests.remove(&request_id);
        }
        match request.stream_id {
            Some(stream_id) => {
                self.request_streams.remove(&stream_id);
                self.early_streams.remove(stream_id);
            }
            None => self.waiting_requests.retain(|id| *id != request_id),
        }
        // Nobody reads the rest, but it must not block the connection.
        if let Some(stream_id) = request.stream_id
            && request.paused
            && !request.receive_ended
        {
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: true,
            });
        }
        // A FETCH may have waited for it.
        self.check_joining_fetches();
    }
}
