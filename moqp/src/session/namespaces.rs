//! What PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS have in common: they have
//! no data, their prefixes must not overlap, and whoever serves them can end them in good order.

use std::collections::BTreeSet;

use bytes::Bytes;

use super::bidi_stream_control::{Request, Track, TrackSettings};
use super::request_stream::RequestStream;
use super::{MoQSession, api_error};
use crate::code::{RequestErrorCode, ResetStreamErrorCode};
use crate::framer::{Frame, FrameType, StreamContext, is_name_too_long};
use crate::message::{ControlMessage, RequestError};
use crate::stats::MoQStatsEvent;
use crate::track::{FullTrackName, TrackNamespace};
use crate::{Error, Event, RequestId};

/// What a namespace takes in memory, next to its fields.
const NAMESPACE_BYTES: usize = 64;
const FIELD_BYTES: usize = size_of::<Bytes>();

/// What the publisher has reported on a SUBSCRIBE_NAMESPACE, and has not taken back. The two
/// others report nothing that lasts.
#[derive(Debug, Default)]
pub(super) struct Namespaces {
    /// In full, so that they stay the same when the prefix changes.
    reported: BTreeSet<TrackNamespace>,
    bytes: usize,
}

fn bytes_of(namespace: &TrackNamespace) -> usize {
    let fields = namespace.0.iter().map(|field| field.len() + FIELD_BYTES);
    NAMESPACE_BYTES + fields.sum::<usize>()
}

impl Namespaces {
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// `false`: it is there already.
    pub(super) fn insert(&mut self, namespace: TrackNamespace) -> bool {
        let bytes = bytes_of(&namespace);
        let is_new = self.reported.insert(namespace);
        self.bytes += if is_new { bytes } else { 0 };
        is_new
    }

    /// `false`: it is not there.
    pub(super) fn remove(&mut self, namespace: &TrackNamespace) -> bool {
        let was_there = self.reported.remove(namespace);
        self.bytes -= if was_there { bytes_of(namespace) } else { 0 };
        was_there
    }

    /// Those that do not match can no longer be named, so they are gone.
    fn set_prefix(&mut self, prefix: &TrackNamespace) {
        self.reported.retain(|name| name.starts_with(prefix));
        self.bytes = self.reported.iter().map(bytes_of).sum();
    }
}

/// The first field says whose it is (2.4.3, 6.5).
fn is_reserved(namespace: &TrackNamespace) -> bool {
    let first = namespace.0.first();
    first.is_some_and(|field| field[..] == *b"." || field[..] == *b".session")
}

/// We have no session-level tracks, and nothing may have the name `.`.
pub(super) fn check_requested_namespace(namespace: &TrackNamespace) -> Result<(), RequestError> {
    if is_reserved(namespace) {
        let code = RequestErrorCode::DOES_NOT_EXIST;
        return Err(RequestError::new(code, "a reserved namespace"));
    }
    Ok(())
}

pub(super) fn check_published_namespace(namespace: &TrackNamespace) -> Result<(), Error> {
    if is_reserved(namespace) {
        return Err(api_error("applications do not publish in this namespace"));
    }
    Ok(())
}

fn overlaps(one: &TrackNamespace, other: &TrackNamespace) -> bool {
    one.starts_with(other) || other.starts_with(one)
}

pub(super) fn is_about_namespaces(request: FrameType) -> bool {
    use FrameType::{PublishNamespace, SubscribeNamespace, SubscribeTracks};
    matches!(
        request,
        PublishNamespace | SubscribeNamespace | SubscribeTracks
    )
}

/// 9.4.1: a REDIRECT of such a request names no track.
pub(super) fn names_a_track(request: FrameType, error: &RequestError) -> bool {
    let redirect = error.redirect.as_ref();
    is_about_namespaces(request)
        && redirect.is_some_and(|redirect| !redirect.full_track_name.track_name.is_empty())
}

/// 9.4.1: only a server knows of other servers.
pub(super) fn has_uri(error: &RequestError) -> bool {
    let redirect = error.redirect.as_ref();
    redirect.is_some_and(|redirect| !redirect.connect_uri.is_empty())
}

impl MoQSession {
    fn new_namespace_request(
        &self,
        request: FrameType,
        namespace: TrackNamespace,
        settings: TrackSettings,
        stream: RequestStream,
    ) -> Request {
        Request::new(
            self.context.now(),
            request,
            FullTrackName::new(namespace, ""),
            stream,
            settings,
            Track::Namespaces(Namespaces::default()),
        )
    }

    /// `frame` has our next Request ID.
    pub(super) fn send_namespace_request(
        &mut self,
        request_id: RequestId,
        request: FrameType,
        namespace: TrackNamespace,
        settings: TrackSettings,
        frame: Frame,
    ) -> Result<(), Error> {
        let message = self.encode(StreamContext::None, frame)?;
        let stream = RequestStream::waiting();
        let request = self.new_namespace_request(request, namespace, settings, stream);
        self.add_our_request(request_id, request, message);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // What a request comes with.
    pub(super) fn add_namespace_request(
        &mut self,
        stream: RequestStream,
        wire_id: u64,
        request: FrameType,
        namespace: TrackNamespace,
        settings: TrackSettings,
        message: ControlMessage,
    ) {
        let ended = stream.stream_id().filter(|_| stream.has_receive_ended());
        let request = self
            .new_namespace_request(request, namespace, settings, stream)
            .of_peer(wire_id);
        self.add_peer_request(request, message);
        if let Some(stream_id) = ended {
            // At draft 18, it may be cancelled already.
            self.read_request_stream(stream_id, false);
        }
    }

    pub(super) fn accept_namespace_request(
        &mut self,
        request_id: RequestId,
        request: FrameType,
        frame: Frame,
        success: MoQStatsEvent,
    ) -> Result<(), Error> {
        self.check_answer(request_id, request)?;
        let message = self.encode_on_request(request_id, frame)?;
        self.queue_on_request(request_id, message, false);
        self.stats(request_id, success);
        self.accept(request_id);
        Ok(())
    }

    pub(super) fn on_namespace_request_ok(
        &mut self,
        request_id: RequestId,
        ok: ControlMessage,
        success: MoQStatsEvent,
    ) {
        if let Some(request) = self.requests.get_mut(request_id) {
            request.accepted = true;
        }
        self.stats(request_id, success);
        self.emit(Event::Control {
            request_id,
            message: ok,
        });
    }

    // --- Prefixes

    /// Whether another request of the same kind and from the same side has a prefix that
    /// overlaps (3.6, 4.2). One that has no answer yet counts too, and so does a prefix that an
    /// update asks for. `except`: the request that gets a new prefix.
    pub(super) fn has_overlap(
        &self,
        kind: FrameType,
        is_ours: bool,
        prefix: &TrackNamespace,
        except: Option<RequestId>,
    ) -> bool {
        self.requests.iter().any(|(request_id, request)| {
            request.request == kind
                && request.is_ours == is_ours
                && Some(request_id) != except
                && request.prefixes().any(|other| overlaps(prefix, other))
        })
    }

    pub(super) fn check_our_prefix(
        &self,
        kind: FrameType,
        prefix: &TrackNamespace,
        except: Option<RequestId>,
    ) -> Result<(), Error> {
        if self.has_overlap(kind, true, prefix, except) {
            return Err(api_error("the prefix overlaps with that of another one"));
        }
        Ok(())
    }

    pub(super) fn check_peer_prefix(
        &self,
        kind: FrameType,
        prefix: &TrackNamespace,
        except: Option<RequestId>,
    ) -> Result<(), RequestError> {
        if self.has_overlap(kind, false, prefix, except) {
            let code = RequestErrorCode::PREFIX_OVERLAP;
            return Err(RequestError::new(code, "there is one with such a prefix"));
        }
        Ok(())
    }

    /// What follows on the stream is relative to the new prefix (9.5.2).
    pub(super) fn set_prefix(&mut self, request_id: RequestId, prefix: &TrackNamespace) {
        if let Some(request) = self.requests.get_mut(request_id)
            && let Track::Namespaces(namespaces) = &mut request.track
        {
            namespaces.set_prefix(prefix);
            request.full_track_name.track_namespace = prefix.clone();
        }
    }

    pub(super) fn namespace_prefix(&self, request_id: RequestId) -> Option<&TrackNamespace> {
        let request = self.requests.get(request_id)?;
        matches!(request.track, Track::Namespaces(_))
            .then_some(&request.full_track_name.track_namespace)
    }

    // --- Reports of the publisher, which get no answer

    /// Whether we may report something on this request now. Returns its prefix.
    pub(super) fn check_report(
        &self,
        request_id: RequestId,
        kind: FrameType,
    ) -> Result<&TrackNamespace, Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        if request.is_ours || request.request != kind {
            return Err(api_error("the message does not fit its request"));
        }
        if !request.accepted {
            return Err(api_error("the request needs an answer first"));
        }
        Ok(&request.full_track_name.track_namespace)
    }

    /// If the peer does not read what we have to say, the request ends (4.2.2).
    pub(super) fn queue_report(&mut self, request_id: RequestId, message: Bytes) {
        self.queue_on_request(request_id, message, false);
        let limit = self.context.settings().max_namespace_bytes as u64;
        let request = self.requests.get(request_id);
        if request.is_some_and(|request| request.stream.unwritten() > limit) {
            let code = ResetStreamErrorCode::TOO_FAR_BEHIND;
            self.emit_cancel(request_id, code);
            self.abandon_request(request_id, code);
        }
    }

    // --- The end

    /// We have served it, and there is nothing more to report.
    pub(super) fn finish_namespace_request(&mut self, request_id: RequestId) -> Result<(), Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        if !matches!(request.track, Track::Namespaces(_)) {
            return Err(api_error("a subscription ends with a code or PublishDone"));
        }
        if request.is_ours {
            return Err(api_error("our own request ends with a code"));
        }
        if !request.accepted {
            return Err(api_error("the request needs an answer first"));
        }
        self.stats_ended(request_id, true);
        self.close_namespace_request(request_id);
        Ok(())
    }

    /// The peer has sent a FIN that ends it.
    pub(super) fn on_namespace_request_finished(&mut self, request_id: RequestId) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let accepted = request.accepted;
        self.stats_ended(request_id, false);
        self.emit(Event::Cancel {
            request_id,
            code: None,
        });
        if accepted {
            self.close_namespace_request(request_id);
        } else {
            // A FIN from us would need an answer in front of it.
            self.abandon_request(request_id, ResetStreamErrorCode::CANCELLED);
        }
    }

    fn close_namespace_request(&mut self, request_id: RequestId) {
        self.finish_request_stream(request_id);
        self.remove_request(request_id, ResetStreamErrorCode::CANCELLED);
        self.check_for_close_on_drain();
    }

    /// As in moxygen, only the end of a request that was accepted counts.
    pub(super) fn stats_ended(&mut self, request_id: RequestId, by_us: bool) {
        let Some(request) = self.requests.get(request_id) else {
            return;
        };
        let by_requester = request.is_ours == by_us;
        let event = match request.request {
            _ if !request.accepted => return,
            FrameType::PublishNamespace if by_requester => MoQStatsEvent::PublishNamespaceDone,
            FrameType::PublishNamespace => MoQStatsEvent::PublishNamespaceCancel,
            FrameType::SubscribeNamespace if by_requester => MoQStatsEvent::UnsubscribeNamespace,
            _ => return,
        };
        self.stats(request_id, event);
    }
}

/// `None`: no namespace, or no track with this name, can be that long (8.7).
pub(super) fn join(
    prefix: &TrackNamespace,
    suffix: &TrackNamespace,
    track_name: &[u8],
) -> Option<TrackNamespace> {
    let namespace = prefix.join(suffix);
    (!is_name_too_long(&namespace, track_name.len())).then_some(namespace)
}
