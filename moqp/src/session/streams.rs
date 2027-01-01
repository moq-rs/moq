//! What the peer sends, sorted by stream.

use bytes::Bytes;

use super::MoQSession;
use super::joining_fetch::JoiningFetch;
use super::namespaces::check_requested_namespace;
use super::receive_streams::DataHeader;
use super::request_stream::RequestStream;
use crate::codec::{MoQControlCodec, MoQObjectStreamCodec, ObjectStreamItem};
use crate::framer::{
    Datagram, Frame, FrameType, StreamContext, StreamHeader, parse_datagram, parse_frame,
};
use crate::{
    AuthToken, Direction, MoQStatsEvent, RequestError, RequestErrorCode, RequestId,
    ResetStreamErrorCode, SessionCloseErrorCode, StreamId, TransportAction,
};

/// Streams that wait for the end of the setup. moxygen has the same number.
pub(crate) const MAX_EARLY_STREAMS: usize = 100;

/// A stream that the peer opened.
#[derive(Debug)]
pub(super) enum PeerStream {
    /// Unidirectional. What it is for has not arrived yet.
    Unknown(MoQObjectStreamCodec),
    Control(MoQControlCodec),
    /// Its request has not arrived yet, or waits for the end of the setup.
    Request(RequestStream),
    /// Padding, or a request that has ended. What still arrives is thrown away,
    /// but read, so that it does not use up the flow control.
    Discard,
}

/// Request and data streams that arrived before the setup was complete, in
/// their order.
#[derive(Debug, Default)]
pub(super) struct EarlyStreams {
    streams: Vec<EarlyStream>,
    bytes: usize,
}

#[derive(Debug)]
struct EarlyStream {
    stream_id: StreamId,
    bytes: usize,
    fin: bool,
    /// We stopped reading it.
    paused: bool,
}

impl EarlyStreams {
    fn get_mut(&mut self, stream_id: StreamId) -> Option<&mut EarlyStream> {
        self.streams
            .iter_mut()
            .find(|stream| stream.stream_id == stream_id)
    }

    pub(super) fn remove(&mut self, stream_id: StreamId) {
        let find = |stream: &EarlyStream| stream.stream_id == stream_id;
        if let Some(index) = self.streams.iter().position(find) {
            self.bytes -= self.streams.remove(index).bytes;
        }
    }

    #[cfg(test)]
    pub(super) fn is_consistent(&self) -> bool {
        self.bytes == self.streams.iter().map(|stream| stream.bytes).sum()
    }
}

impl MoQSession {
    /// Whether the transport has announced this stream before. It should not do that twice.
    fn is_known(&self, stream_id: StreamId) -> bool {
        self.peer_streams.contains_key(&stream_id)
            || self.receive.contains(stream_id)
            || self.requests.by_stream(stream_id).is_some()
            || self.requests.has_joining(stream_id)
    }

    pub(super) fn on_new_uni_stream(&mut self, stream_id: StreamId) {
        if !self.is_known(stream_id) {
            let codec = MoQObjectStreamCodec::new(self.context.version());
            self.peer_streams
                .insert(stream_id, PeerStream::Unknown(codec));
        }
    }

    pub(super) fn on_new_bidi_stream(&mut self, stream_id: StreamId) {
        if self.is_known(stream_id) {
            return;
        }
        let request = PeerStream::Request(RequestStream::of_peer(stream_id));
        self.peer_streams.insert(stream_id, request);
        if !self.control.is_setup_complete() && !self.keep_early_stream(stream_id, 0, false) {
            self.cancel_request(stream_id, ResetStreamErrorCode::EXCESSIVE_LOAD);
        }
    }

    pub(super) fn on_stream_data(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        let len = data.len();
        if let Some(request_id) = self.requests.by_stream(stream_id) {
            if let Some(request) = self.requests.get_mut(request_id) {
                request.stream.push(data);
            }
            // An answer to us that is faster than the peer's SETUP.
            if !self.control.is_setup_complete()
                && self.early_streams.get_mut(stream_id).is_none()
                && !self.keep_early_stream(stream_id, 0, false)
            {
                let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
                return self.on_request_failed(request_id, code, "too many early streams");
            }
        } else if self.requests.has_joining(stream_id) {
            return self.on_joining_fetch_data(stream_id, data, fin);
        } else if let Some(stream) = self.peer_streams.get_mut(&stream_id) {
            match stream {
                PeerStream::Control(codec) => codec.push(data),
                PeerStream::Request(stream) => stream.push(data),
                PeerStream::Unknown(codec) => {
                    codec.push(data);
                    self.receive.on_data(&self.context);
                }
                PeerStream::Discard => {}
            }
        } else {
            // If it is not there either, it has ended before.
            self.receive.push(&self.context, stream_id, data);
        }
        if let Some(early) = self.early_streams.get_mut(stream_id) {
            early.bytes += len;
            early.fin |= fin;
            self.early_streams.bytes += len;
            self.limit_early_stream(stream_id);
        } else {
            self.read_stream(stream_id, fin);
        }
    }

    fn read_stream(&mut self, stream_id: StreamId, fin: bool) {
        if self.requests.by_stream(stream_id).is_some() {
            return self.read_request_stream(stream_id, fin);
        }
        match self.peer_streams.get(&stream_id) {
            Some(PeerStream::Unknown(_)) => self.read_stream_type(stream_id, fin),
            Some(PeerStream::Control(_)) => self.read_control_stream(stream_id, fin),
            Some(PeerStream::Request(_)) => self.read_request(stream_id, fin),
            Some(PeerStream::Discard) if fin => {
                self.peer_streams.remove(&stream_id);
            }
            Some(PeerStream::Discard) => {}
            None => self.read_data_stream(stream_id, fin),
        }
    }

    pub(super) fn on_reset_stream(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        self.early_streams.remove(stream_id);
        if let Some(request_id) = self.requests.by_stream(stream_id) {
            return self.on_request_reset(request_id, code);
        }
        if self.take_joining_fetch(stream_id).is_some() {
            return self.on_unanswered_reset(stream_id);
        }
        match self.peer_streams.get(&stream_id) {
            Some(PeerStream::Control(_)) => self.violation("the control stream was reset"),
            Some(PeerStream::Request(_)) => {
                self.peer_streams.remove(&stream_id);
                self.on_unanswered_reset(stream_id);
            }
            Some(PeerStream::Unknown(_) | PeerStream::Discard) => {
                self.peer_streams.remove(&stream_id);
            }
            None => {
                let (context, output) = (&self.context, &mut self.output);
                let ended = self.receive.on_reset(context, output, stream_id, code);
                self.on_streams_ended(ended);
            }
        }
    }

    /// Of a request that nobody has seen. Our half ends as well.
    fn on_unanswered_reset(&mut self, stream_id: StreamId) {
        self.act(TransportAction::ResetStream {
            stream_id,
            code: ResetStreamErrorCode::CANCELLED,
        });
        self.check_for_close_on_drain();
    }

    pub(super) fn on_stop_sending(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        if self.control.is_ours(stream_id) {
            return self.violation("the peer does not read our control stream");
        }
        let is_request = matches!(
            self.peer_streams.get(&stream_id),
            Some(PeerStream::Request(_))
        );
        if is_request || self.requests.has_joining(stream_id) {
            return self.cancel_request(stream_id, ResetStreamErrorCode::CANCELLED);
        }
        if let Some(request_id) = self.requests.by_stream(stream_id) {
            return self.on_request_stop_sending(request_id, stream_id, code);
        }
        if let Some(name) = self.send.by_stream(stream_id) {
            return self.cancel_data_stream(name, code);
        }
        self.send
            .on_stop_sending(&self.context, &mut self.output, stream_id, code);
        self.check_for_close_on_drain();
    }

    pub(super) fn on_datagram(&mut self, data: &Bytes) {
        match parse_datagram(data) {
            Ok(Datagram::Object {
                track_alias,
                header,
                last_in_group,
                payload,
            }) => {
                let (context, output) = (&self.context, &mut self.output);
                let datagram = (header, last_in_group, payload);
                self.receive
                    .on_datagram(context, output, track_alias, datagram);
            }
            Ok(Datagram::Padding) => {}
            Err(error) => self.close_on(error),
        }
    }

    // --- Unidirectional streams

    fn read_stream_type(&mut self, stream_id: StreamId, fin: bool) {
        let Some(PeerStream::Unknown(mut codec)) = self.peer_streams.remove(&stream_id) else {
            return;
        };
        let header = match codec.poll_item() {
            Ok(Some(ObjectStreamItem::Header(header))) => header,
            Ok(_) if fin => return self.violation("a stream ends inside its header"),
            Ok(_) => {
                self.peer_streams
                    .insert(stream_id, PeerStream::Unknown(codec));
                return;
            }
            Err(error) => return self.close_on(error),
        };
        match header {
            StreamHeader::Setup => {
                if !self.control.on_peer_stream() {
                    return self.violation("a second control stream");
                }
                let mut control = MoQControlCodec::new();
                control.push(codec.into_buffered());
                self.peer_streams
                    .insert(stream_id, PeerStream::Control(control));
                self.read_control_stream(stream_id, fin);
            }
            StreamHeader::Padding => {
                if !fin {
                    self.peer_streams.insert(stream_id, PeerStream::Discard);
                }
            }
            StreamHeader::Subgroup(header) => {
                self.add_data_stream(stream_id, codec, DataHeader::Subgroup(header), fin);
            }
            StreamHeader::Fetch { request_id } => {
                match self.receive.take_expected_fetch(request_id) {
                    Some(fetch) => {
                        self.add_data_stream(stream_id, codec, DataHeader::Fetch(fetch), fin);
                    }
                    // The request has ended, or has its stream.
                    None => self.refuse_data_stream(stream_id, fin),
                }
            }
        }
    }

    fn add_data_stream(
        &mut self,
        stream_id: StreamId,
        codec: MoQObjectStreamCodec,
        header: DataHeader,
        fin: bool,
    ) {
        let bytes = codec.buffered();
        self.receive.add_stream(stream_id, codec, header);
        if self.control.is_setup_complete() {
            self.read_data_stream(stream_id, fin);
        } else if !self.keep_early_stream(stream_id, bytes, fin) {
            self.receive.remove_unread(stream_id);
            self.refuse_data_stream(stream_id, fin);
        }
    }

    fn read_control_stream(&mut self, stream_id: StreamId, fin: bool) {
        // Closing the session removes the stream, and so ends the loop.
        while let Some(PeerStream::Control(codec)) = self.peer_streams.get_mut(&stream_id) {
            let (raw, message) = match codec.poll_encoded_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) if fin => return self.violation("the control stream has ended"),
                Ok(None) => return,
                Err(error) => return self.close_on(error),
            };
            self.emit_frame(Direction::Received, stream_id, &message);
            match parse_frame(self.context.version(), StreamContext::None, &raw) {
                Ok(Frame::Setup(setup)) => self.on_setup(setup),
                Ok(Frame::Goaway { goaway, request_id }) => self.on_goaway(goaway, request_id),
                Ok(_) => self.violation("this message does not belong on the control stream"),
                Err(error) => self.close_on(error),
            }
        }
    }

    /// Nobody waits for it: it belongs to a request that has ended, or there were
    /// too many streams before the setup.
    fn refuse_data_stream(&mut self, stream_id: StreamId, fin: bool) {
        if !fin {
            let code = if self.control.is_setup_complete() {
                ResetStreamErrorCode::CANCELLED
            } else {
                ResetStreamErrorCode::EXCESSIVE_LOAD
            };
            self.act(TransportAction::StopSending { stream_id, code });
        }
    }

    // --- Request streams

    pub(super) fn has_open_requests(&self) -> bool {
        let is_request = |stream: &PeerStream| matches!(stream, PeerStream::Request(_));
        self.requests.has_open() || self.peer_streams.values().any(is_request)
    }

    fn read_request(&mut self, stream_id: StreamId, fin: bool) {
        let Some(PeerStream::Request(mut stream)) = self.peer_streams.remove(&stream_id) else {
            return;
        };
        if fin {
            stream.on_receive_ended();
        }
        let raw = match stream.poll_frame(&self.context, &mut self.output) {
            Ok(Some(raw)) => raw,
            Ok(None) if fin => return self.violation("a stream ends before its request"),
            Ok(None) => {
                self.peer_streams
                    .insert(stream_id, PeerStream::Request(stream));
                return;
            }
            Err(error) => return self.close_on(error),
        };
        let frame = match parse_frame(self.context.version(), StreamContext::None, &raw) {
            Ok(frame) => frame,
            Err(error) => return self.close_on(error),
        };
        let Some((request, wire_id)) = frame.request() else {
            return self.violation("a request stream does not start with a request");
        };
        if !self.check_peer_request_id(wire_id) {
            return;
        }
        if self.control.is_draining() {
            let error = RequestError::new(RequestErrorCode::GOING_AWAY, "the session is ending");
            return self.reject_request(stream, request, error);
        }
        if let Some(namespace) = frame.track_namespace()
            && let Err(error) = check_requested_namespace(namespace)
        {
            return self.reject_request(stream, request, error);
        }
        match frame {
            Frame::Subscribe { subscribe, .. } => {
                self.on_subscribe(stream, wire_id, subscribe);
            }
            Frame::Fetch { fetch, .. } => {
                self.on_fetch(stream, wire_id, fetch);
            }
            Frame::JoiningFetch {
                joining_request_id,
                start,
                params,
                ..
            } => {
                let joining = JoiningFetch {
                    wire_id,
                    joining_request_id,
                    start,
                    params,
                    stream,
                };
                self.on_joining_fetch(stream_id, joining);
            }
            Frame::TrackStatus { track_status, .. } => {
                self.on_track_status(stream, wire_id, track_status);
            }
            Frame::Publish {
                track_alias,
                publish,
                ..
            } => {
                self.on_publish(stream, wire_id, track_alias, publish);
            }
            Frame::PublishNamespace {
                publish_namespace, ..
            } => self.on_publish_namespace(stream, wire_id, publish_namespace),
            Frame::SubscribeNamespace {
                subscribe_namespace,
                ..
            } => self.on_subscribe_namespace(stream, wire_id, subscribe_namespace),
            Frame::SubscribeTracks {
                subscribe_tracks, ..
            } => self.on_subscribe_tracks(stream, wire_id, subscribe_tracks),
            _ => {} // `Frame::request` knows no others.
        }
    }

    /// `false`: the session is closed.
    pub(super) fn check_peer_request_id(&mut self, wire_id: u64) -> bool {
        let is_new = self.requests.use_peer_id(wire_id);
        if !is_new {
            self.close_with(
                SessionCloseErrorCode::INVALID_REQUEST_ID,
                "a Request ID of the wrong side, or one that was used before",
            );
        }
        is_new
    }

    /// We allow no aliases (8.9). `false`: the session is closed.
    pub(super) fn check_peer_tokens(&mut self, tokens: &[AuthToken]) -> bool {
        let code = tokens.iter().find_map(|token| match token {
            AuthToken::UseValue { .. } => None,
            AuthToken::Register { .. } => Some(SessionCloseErrorCode::AUTH_TOKEN_CACHE_OVERFLOW),
            AuthToken::UseAlias { .. } | AuthToken::Delete { .. } => {
                Some(SessionCloseErrorCode::UNKNOWN_AUTH_TOKEN_ALIAS)
            }
        });
        if let Some(code) = code {
            self.close_with(code, "aliases for tokens are not allowed");
        }
        code.is_none()
    }

    /// REQUEST_ERROR, then FIN. The application never sees the request.
    pub(super) fn reject_request(
        &mut self,
        mut stream: RequestStream,
        request: FrameType,
        error: RequestError,
    ) {
        let request_id = self.requests.name_peer_request();
        self.stats_rejected(request_id, request, error.error_code);
        let context = StreamContext::Request {
            request,
            update: false,
        };
        match self.encode(context, Frame::RequestError(error)) {
            Ok(message) => {
                let finished = stream.send(&self.context, &mut self.output, message, true);
                self.track_finished(finished);
            }
            // A code and a short text always fit.
            Err(_) => {
                return self.close_with(SessionCloseErrorCode::INTERNAL_ERROR, "encoding failed");
            }
        }
        if let Some(stream_id) = stream.stream_id()
            && !stream.has_receive_ended()
        {
            self.peer_streams.insert(stream_id, PeerStream::Discard);
        }
        self.check_for_close_on_drain();
    }

    // --- Reports

    /// About a request that is open.
    pub(super) fn stats(&mut self, request_id: RequestId, event: MoQStatsEvent) {
        if self.context.settings().events.stats
            && let Some(request) = self.requests.get(request_id)
        {
            let is_publisher = request.is_publisher();
            // The application does not know a FETCH that stands in for a fill.
            let request_id = self.requests.fill_of(request_id).unwrap_or(request_id);
            self.emit_stats(request_id, is_publisher, event);
        }
    }

    pub(super) fn stats_rejected(
        &mut self,
        request_id: RequestId,
        request: FrameType,
        code: RequestErrorCode,
    ) {
        use MoQStatsEvent as Stats;
        let (by_subscriber, event) = match request {
            FrameType::Subscribe => (true, Stats::SubscribeError(code)),
            FrameType::Fetch => (true, Stats::FetchError(code)),
            FrameType::TrackStatus => (true, Stats::TrackStatus),
            FrameType::SubscribeNamespace => (true, Stats::SubscribeNamespaceError(code)),
            FrameType::SubscribeTracks => (true, Stats::SubscribeTracksError(code)),
            FrameType::Publish => (false, Stats::PublishError(code)),
            FrameType::PublishNamespace => (false, Stats::PublishNamespaceError(code)),
        };
        if self.context.settings().events.stats {
            let is_ours = matches!(request_id, RequestId::Local(_));
            self.emit_stats(request_id, is_ours != by_subscriber, event);
        }
    }

    fn emit_stats(&mut self, request_id: RequestId, is_publisher: bool, event: MoQStatsEvent) {
        if is_publisher {
            self.output
                .publisher_stats(&self.context, request_id, event);
        } else {
            self.output
                .subscriber_stats(&self.context, request_id, event);
        }
    }

    /// Ends both halves without an answer.
    fn cancel_request(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        self.early_streams.remove(stream_id);
        self.take_joining_fetch(stream_id);
        self.peer_streams.remove(&stream_id);
        self.act(TransportAction::ResetStream { stream_id, code });
        self.act(TransportAction::StopSending { stream_id, code });
        self.check_for_close_on_drain();
    }

    // --- Streams that arrive before the setup is complete

    /// `false`: there are too many.
    fn keep_early_stream(&mut self, stream_id: StreamId, bytes: usize, fin: bool) -> bool {
        if self.early_streams.streams.len() >= MAX_EARLY_STREAMS {
            return false;
        }
        self.early_streams.streams.push(EarlyStream {
            stream_id,
            bytes,
            fin,
            paused: false,
        });
        self.early_streams.bytes += bytes;
        self.limit_early_stream(stream_id);
        true
    }

    /// Stops reading a stream that holds too much, or that makes all of them
    /// hold too much.
    fn limit_early_stream(&mut self, stream_id: StreamId) {
        let limits = self.context.settings().buffering_thresholds;
        let session_is_full = self.early_streams.bytes >= limits.per_session_receive;
        if let Some(early) = self.early_streams.get_mut(stream_id)
            && !early.paused
            && !early.fin
            && (session_is_full || early.bytes >= limits.per_stream_receive)
        {
            early.paused = true;
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: false,
            });
        }
    }

    pub(super) fn release_early_streams(&mut self) {
        for early in std::mem::take(&mut self.early_streams).streams {
            let stream_id = early.stream_id;
            // First, because reading it may show that it has to wait again.
            if early.paused && !early.fin {
                self.act(TransportAction::SetReadable {
                    stream_id,
                    enabled: true,
                });
            }
            self.read_stream(stream_id, early.fin);
        }
    }
}
