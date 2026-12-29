//! What the peer sends, sorted by stream.

use bytes::Bytes;

use super::MoQSession;
use crate::moq_codec::{MoQControlCodec, MoQObjectStreamCodec, ObjectStreamItem};
use crate::moq_framer::{
    Datagram, Frame, FrameType, StreamContext, StreamHeader, parse_datagram, parse_frame,
};
use crate::{
    Direction, Event, MoQStatsEvent, RequestError, RequestErrorCode, RequestId,
    ResetStreamErrorCode, SessionCloseErrorCode, StreamId, Timed, TransportAction,
};

/// Streams that wait for the end of the setup. moxygen has the same number.
pub(crate) const MAX_EARLY_STREAMS: usize = 100;

/// A stream that the peer opened.
#[derive(Debug)]
pub(super) enum PeerStream {
    /// Unidirectional. What it is for has not arrived yet.
    Unknown(MoQObjectStreamCodec),
    Control(MoQControlCodec),
    /// A subgroup or a FETCH response. It waits for the end of the setup.
    Data(MoQObjectStreamCodec),
    /// Its request has not arrived yet, or waits for the end of the setup.
    Request(MoQControlCodec),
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

    fn remove(&mut self, stream_id: StreamId) {
        let find = |stream: &EarlyStream| stream.stream_id == stream_id;
        if let Some(index) = self.streams.iter().position(find) {
            self.bytes -= self.streams.remove(index).bytes;
        }
    }
}

impl MoQSession {
    pub(super) fn on_new_uni_stream(&mut self, stream_id: StreamId) {
        let codec = MoQObjectStreamCodec::new(self.version);
        self.peer_streams
            .entry(stream_id)
            .or_insert(PeerStream::Unknown(codec));
    }

    pub(super) fn on_new_bidi_stream(&mut self, stream_id: StreamId) {
        if self.peer_streams.contains_key(&stream_id) {
            return;
        }
        let codec = MoQControlCodec::new(self.version);
        self.peer_streams
            .insert(stream_id, PeerStream::Request(codec));
        if !self.is_setup_complete() && !self.keep_early_stream(stream_id, 0, false) {
            self.cancel_request(stream_id, ResetStreamErrorCode::EXCESSIVE_LOAD);
        }
    }

    pub(super) fn on_stream_data(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        let len = data.len();
        // A stream that we do not know has ended before.
        match self.peer_streams.get_mut(&stream_id) {
            Some(PeerStream::Control(codec) | PeerStream::Request(codec)) => codec.push(data),
            Some(PeerStream::Unknown(codec) | PeerStream::Data(codec)) => codec.push(data),
            Some(PeerStream::Discard) | None => {}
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
        match self.peer_streams.get(&stream_id) {
            Some(PeerStream::Unknown(_)) => self.read_stream_type(stream_id, fin),
            Some(PeerStream::Control(_)) => self.read_control_stream(stream_id, fin),
            Some(PeerStream::Data(_)) => self.refuse_data_stream(stream_id, fin),
            Some(PeerStream::Request(_)) => self.read_request(stream_id, fin),
            Some(PeerStream::Discard) if fin => {
                self.peer_streams.remove(&stream_id);
            }
            Some(PeerStream::Discard) | None => {}
        }
    }

    pub(super) fn on_reset_stream(&mut self, stream_id: StreamId) {
        self.early_streams.remove(stream_id);
        match self.peer_streams.get(&stream_id) {
            Some(PeerStream::Control(_)) => self.violation("the control stream was reset"),
            Some(PeerStream::Request(_)) => {
                self.peer_streams.remove(&stream_id);
                self.act(TransportAction::ResetStream {
                    stream_id,
                    code: ResetStreamErrorCode::CANCELLED,
                });
                self.check_for_close_on_drain();
            }
            _ => {
                self.peer_streams.remove(&stream_id);
            }
        }
    }

    pub(super) fn on_stop_sending(&mut self, stream_id: StreamId) {
        if self.control_stream == Some(stream_id) {
            return self.violation("the peer does not read our control stream");
        }
        if let Some(PeerStream::Request(_)) = self.peer_streams.get(&stream_id) {
            return self.cancel_request(stream_id, ResetStreamErrorCode::CANCELLED);
        }
        // The transport drops what we sent, and will not report that it arrived.
        self.egress.on_write_complete(stream_id);
        self.check_for_close_on_drain();
    }

    pub(super) fn on_datagram(&mut self, data: &Bytes) {
        match parse_datagram(data) {
            // There is no track yet that an object could belong to.
            Ok(Datagram::Object { .. } | Datagram::Padding) => {}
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
                if self.peer_control_stream.is_some() {
                    return self.violation("a second control stream");
                }
                self.peer_control_stream = Some(stream_id);
                let mut control = MoQControlCodec::new(self.version);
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
            StreamHeader::Subgroup(_) | StreamHeader::Fetch { .. } => {
                let bytes = codec.buffered();
                self.peer_streams.insert(stream_id, PeerStream::Data(codec));
                if self.is_setup_complete() || !self.keep_early_stream(stream_id, bytes, fin) {
                    self.refuse_data_stream(stream_id, fin);
                }
            }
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
            match parse_frame(self.version, StreamContext::None, &raw) {
                Ok(Frame::Setup(setup)) => self.on_setup(setup),
                Ok(Frame::Goaway { goaway, request_id }) => self.on_goaway(goaway, request_id),
                Ok(_) => self.violation("this message does not belong on the control stream"),
                Err(error) => self.close_on(error),
            }
        }
    }

    /// We have asked for no data, so nobody waits for it: it belongs to a PUBLISH
    /// that we refuse, or there were too many streams before the setup.
    fn refuse_data_stream(&mut self, stream_id: StreamId, fin: bool) {
        self.peer_streams.remove(&stream_id);
        if !fin {
            let code = if self.is_setup_complete() {
                ResetStreamErrorCode::CANCELLED
            } else {
                ResetStreamErrorCode::EXCESSIVE_LOAD
            };
            self.act(TransportAction::StopSending { stream_id, code });
        }
    }

    // --- Request streams

    pub(super) fn has_open_requests(&self) -> bool {
        let is_open = |stream: &PeerStream| matches!(stream, PeerStream::Request(_));
        self.peer_streams.values().any(is_open)
    }

    fn read_request(&mut self, stream_id: StreamId, fin: bool) {
        let Some(PeerStream::Request(codec)) = self.peer_streams.get_mut(&stream_id) else {
            return;
        };
        let (raw, message) = match codec.poll_encoded_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) if fin => return self.violation("a stream ends before its request"),
            Ok(None) => return,
            Err(error) => return self.close_on(error),
        };
        self.emit_frame(Direction::Received, stream_id, &message);
        let frame = match parse_frame(self.version, StreamContext::None, &raw) {
            Ok(frame) => frame,
            Err(error) => return self.close_on(error),
        };
        let Some((request, request_id)) = frame.request() else {
            return self.violation("a request stream does not start with a request");
        };
        if request_id % 2 != self.role.peer().first_request_id() {
            return self.close_with(
                SessionCloseErrorCode::INVALID_REQUEST_ID,
                "a Request ID of the wrong side",
            );
        }
        let next = request_id.checked_add(2).unwrap_or(request_id);
        self.next_peer_request_id = self.next_peer_request_id.max(next);

        self.reject_request(stream_id, request);
        if fin {
            self.peer_streams.remove(&stream_id);
        } else {
            self.peer_streams.insert(stream_id, PeerStream::Discard);
        }
        self.check_for_close_on_drain();
    }

    /// REQUEST_ERROR, then FIN.
    fn reject_request(&mut self, stream_id: StreamId, request: FrameType) {
        let error = if self.draining {
            RequestError::new(RequestErrorCode::GOING_AWAY, "the session is ending")
        } else {
            RequestError::new(RequestErrorCode::NOT_SUPPORTED, "not supported")
        };
        self.emit_rejected(request, error.error_code);
        let context = StreamContext::Request {
            request,
            update: false,
        };
        match self.encode(context, Frame::RequestError(error)) {
            Ok(message) => self.send_message(stream_id, message, true),
            // A code and a short text always fit.
            Err(_) => self.close_with(SessionCloseErrorCode::INTERNAL_ERROR, "encoding failed"),
        }
    }

    fn emit_rejected(&mut self, request: FrameType, code: RequestErrorCode) {
        let request_id = RequestId::Peer(self.next_peer_request);
        self.next_peer_request += 1;
        if !self.settings.events.stats {
            return;
        }
        let publisher = |event| Event::PublisherStats { request_id, event };
        let subscriber = |event| Event::SubscriberStats { request_id, event };
        use MoQStatsEvent as Stats;
        let event = match request {
            FrameType::Subscribe => publisher(Stats::SubscribeError(code)),
            FrameType::Fetch => publisher(Stats::FetchError(code)),
            FrameType::TrackStatus => publisher(Stats::TrackStatus),
            FrameType::SubscribeNamespace => publisher(Stats::SubscribeNamespaceError(code)),
            FrameType::SubscribeTracks => publisher(Stats::SubscribeTracksError(code)),
            FrameType::Publish => subscriber(Stats::PublishError(code)),
            FrameType::PublishNamespace => subscriber(Stats::PublishNamespaceError(code)),
        };
        self.events.push_optional(Timed::new(self.now, event));
    }

    /// Ends both halves without an answer.
    fn cancel_request(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        self.early_streams.remove(stream_id);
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
        let limits = self.settings.buffering_thresholds;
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
            self.read_stream(stream_id, early.fin);
            if early.paused && !early.fin && self.peer_streams.contains_key(&stream_id) {
                self.act(TransportAction::SetReadable {
                    stream_id,
                    enabled: true,
                });
            }
        }
    }
}
