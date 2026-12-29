//! A joining FETCH of the peer, which only draft 18 has (10.12.2). It names a subscription
//! instead of a track, so it waits for that one, and goes to the application as a FETCH with
//! an absolute range.

use bytes::Bytes;

use super::MoQSession;
use super::bidi_stream_control::{MAX_UNREAD_REQUEST_BYTES, Track};
use super::request_update::check_range_filters;
use super::streams::PeerStream;
use crate::compat18::{JoiningStart, joining_range};
use crate::moq_codec::MoQControlCodec;
use crate::moq_framer::FrameType;
use crate::timers::TimerId;
use crate::{
    Fetch, FetchParameters, RequestError, RequestErrorCode, RequestId, StreamId, TransportAction,
};

/// So many wait at once.
pub(crate) const MAX_JOINING_FETCHES: usize = 16;

#[derive(Debug)]
pub(super) struct JoiningFetch {
    pub(super) wire_id: u64,
    pub(super) joining_request_id: u64,
    pub(super) start: JoiningStart,
    pub(super) params: FetchParameters,
    pub(super) codec: MoQControlCodec,
    pub(super) fin: bool,
    /// We stopped reading it.
    pub(super) paused: bool,
}

/// The subscription that it names.
enum Joined {
    /// Not there yet, or something has to happen first.
    Waits,
    Ready(RequestId),
    Unknown,
}

impl MoQSession {
    pub(super) fn on_joining_fetch(&mut self, stream_id: StreamId, joining: JoiningFetch) {
        if !self.check_peer_tokens(&joining.params.auth_tokens) {
            return;
        }
        let refused = check_range_filters(&joining.params.range_filters).err();
        let refused = refused.or_else(|| {
            let code = RequestErrorCode::EXCESSIVE_LOAD;
            let is_full = self.joining_fetches.len() >= MAX_JOINING_FETCHES;
            is_full.then(|| RequestError::new(code, "too many FETCHes wait for a subscription"))
        });
        if let Some(error) = refused {
            return self.reject_request(stream_id, FrameType::Fetch, error, joining.fin);
        }
        self.joining_fetches.push(stream_id);
        self.peer_streams
            .insert(stream_id, PeerStream::JoiningFetch(Box::new(joining)));
        let timeout = self.settings.joining_fetch_timeout;
        self.arm(TimerId::JoiningFetch(stream_id), timeout);
        self.check_joining_fetches();
    }

    /// Bytes behind the FETCH.
    pub(super) fn on_joining_fetch_data(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        let Some(PeerStream::JoiningFetch(joining)) = self.peer_streams.get_mut(&stream_id) else {
            return;
        };
        joining.codec.push(data);
        joining.fin |= fin;
        if !joining.fin && !joining.paused && joining.codec.buffered() >= MAX_UNREAD_REQUEST_BYTES {
            joining.paused = true;
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: false,
            });
        }
    }

    fn find_joined(&self, joining_request_id: u64) -> Joined {
        let joined = self.requests.iter().find(|(_, request)| {
            request.wire_id == joining_request_id
                && request.is_subscription()
                && request.is_publisher()
                && !request.is_ending()
        });
        match joined {
            // Updates that came before the FETCH count for it.
            Some((_, request)) if !request.accepted || !request.received_updates.is_empty() => {
                Joined::Waits
            }
            Some((request_id, _)) => Joined::Ready(*request_id),
            // Each request has a stream of its own, so the SUBSCRIBE may come later.
            None if self.peer_request_ids.may_come(joining_request_id) => Joined::Waits,
            None => Joined::Unknown,
        }
    }

    /// After anything that one of them may have waited for.
    pub(super) fn check_joining_fetches(&mut self) {
        for stream_id in self.joining_fetches.clone() {
            let Some(PeerStream::JoiningFetch(joining)) = self.peer_streams.get(&stream_id) else {
                continue;
            };
            match self.find_joined(joining.joining_request_id) {
                Joined::Waits => {}
                Joined::Ready(request_id) => self.resolve_joining_fetch(stream_id, request_id),
                Joined::Unknown => {
                    let code = RequestErrorCode::INVALID_JOINING_REQUEST_ID;
                    let error = RequestError::new(code, "there is no such subscription");
                    self.reject_joining_fetch(stream_id, error);
                }
            }
        }
    }

    fn resolve_joining_fetch(&mut self, stream_id: StreamId, request_id: RequestId) {
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        let Track::Publisher(publisher) = &request.track else {
            return;
        };
        let full_track_name = request.full_track_name.clone();
        let (forward, location) = (request.settings.forward, publisher.joining_location);
        let Some(joining) = self.take_joining_fetch(stream_id) else {
            return;
        };
        let range = joining_range(joining.start, location).filter(|_| forward);
        let Some(range) = range else {
            let reason = if forward {
                "the range is empty"
            } else {
                "the subscription is paused"
            };
            let error = RequestError::new(RequestErrorCode::INVALID_RANGE, reason);
            return self.reject_request(stream_id, FrameType::Fetch, error, joining.fin);
        };
        let mut params = joining.params;
        params.filter = Some(range);
        let fetch = Fetch {
            full_track_name,
            params,
        };
        self.on_fetch(
            stream_id,
            joining.wire_id,
            joining.codec,
            joining.fin,
            fetch,
        );
    }

    fn reject_joining_fetch(&mut self, stream_id: StreamId, error: RequestError) {
        if let Some(joining) = self.take_joining_fetch(stream_id) {
            self.reject_request(stream_id, FrameType::Fetch, error, joining.fin);
        }
    }

    pub(super) fn on_joining_fetch_timeout(&mut self, stream_id: StreamId) {
        let code = RequestErrorCode::TIMEOUT;
        let error = RequestError::new(code, "the subscription was not established in time");
        self.reject_joining_fetch(stream_id, error);
    }

    /// It does not wait any more.
    pub(super) fn take_joining_fetch(&mut self, stream_id: StreamId) -> Option<Box<JoiningFetch>> {
        self.joining_fetches.retain(|waiting| *waiting != stream_id);
        self.timers.cancel(TimerId::JoiningFetch(stream_id));
        if !matches!(
            self.peer_streams.get(&stream_id),
            Some(PeerStream::JoiningFetch(_))
        ) {
            return None;
        }
        let Some(PeerStream::JoiningFetch(joining)) = self.peer_streams.remove(&stream_id) else {
            return None;
        };
        if joining.paused && !joining.fin {
            self.act(TransportAction::SetReadable {
                stream_id,
                enabled: true,
            });
        }
        Some(joining)
    }
}
