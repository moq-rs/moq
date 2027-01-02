//! The trait for whoever can be asked for tracks.

use std::task::Poll;

use crate::RequestId;
use crate::code::RequestErrorCode;
use crate::message::{
    Fetch, FetchError, FetchOk, RequestError, SubscribeError, SubscribeNamespace,
    SubscribeNamespaceError, SubscribeNamespaceOk, SubscribeOk, SubscribeRequest, SubscribeTracks,
    SubscribeTracksError, SubscribeTracksOk, TrackStatus, TrackStatusError, TrackStatusOk,
};

// `Pending`: the answer follows, as a `ControlMessage`.
/// The answer to a SUBSCRIBE.
///
/// [`Poll::Pending`] means that the answer follows later, as a
/// [`ControlMessage`](crate::message::ControlMessage).
pub type SubscribeResult = Result<Poll<SubscribeOk>, SubscribeError>;
/// The answer to a FETCH. For `Pending`, see [`SubscribeResult`].
pub type FetchResult = Result<Poll<FetchOk>, FetchError>;
/// The answer to a TRACK_STATUS. For `Pending`, see [`SubscribeResult`].
pub type TrackStatusResult = Result<Poll<TrackStatusOk>, TrackStatusError>;
/// The answer to a SUBSCRIBE_NAMESPACE. For `Pending`, see [`SubscribeResult`].
pub type SubscribeNamespaceResult = Result<Poll<SubscribeNamespaceOk>, SubscribeNamespaceError>;
/// The answer to a SUBSCRIBE_TRACKS. For `Pending`, see [`SubscribeResult`].
pub type SubscribeTracksResult = Result<Poll<SubscribeTracksOk>, SubscribeTracksError>;

pub(crate) fn not_supported<T>() -> Result<T, RequestError> {
    Err(RequestError::new(
        RequestErrorCode::NOT_SUPPORTED,
        "unimplemented",
    ))
}

/// Whoever can be asked for tracks: an application, a relay, or a session, which passes the request
/// on to its peer.
///
/// Every method has a default, which passes the request on to [`downstream`](Self::downstream), or
/// refuses it with [`NOT_SUPPORTED`](RequestErrorCode::NOT_SUPPORTED) if there is none. So an
/// application implements only what it serves, and a filter only what it changes.
///
/// [`dispatch`](crate::request::dispatch) calls the right method for a request that has arrived.
///
/// # Examples
///
/// ```
/// use std::task::Poll;
///
/// use moqp::RequestId;
/// use moqp::code::RequestErrorCode;
/// use moqp::message::{RequestError, SubscribeOk, SubscribeRequest};
/// use moqp::request::{Publisher, SubscribeResult};
///
/// /// Has one track.
/// struct Clock;
///
/// impl Publisher for Clock {
///     fn subscribe(&mut self, _: RequestId, request: SubscribeRequest) -> SubscribeResult {
///         if request.full_track_name.track_name == "date" {
///             Ok(Poll::Ready(SubscribeOk::default()))
///         } else {
///             Err(RequestError::new(RequestErrorCode::DOES_NOT_EXIST, "no such track"))
///         }
///     }
/// }
/// ```
pub trait Publisher {
    /// Returns who gets the requests that this publisher does not serve itself. With `None`, which
    /// is the default, they are refused.
    fn downstream(&mut self) -> Option<&mut dyn Publisher> {
        None
    }

    /// Asks for the objects of a track.
    fn subscribe(&mut self, request_id: RequestId, request: SubscribeRequest) -> SubscribeResult {
        match self.downstream() {
            Some(downstream) => downstream.subscribe(request_id, request),
            None => not_supported(),
        }
    }
    /// Asks for objects that are already published.
    fn fetch(&mut self, request_id: RequestId, request: Fetch) -> FetchResult {
        match self.downstream() {
            Some(downstream) => downstream.fetch(request_id, request),
            None => not_supported(),
        }
    }
    /// Asks what the publisher knows of a track.
    fn track_status(&mut self, request_id: RequestId, request: TrackStatus) -> TrackStatusResult {
        match self.downstream() {
            Some(downstream) => downstream.track_status(request_id, request),
            None => not_supported(),
        }
    }
    /// Asks which namespaces there are below a prefix.
    fn subscribe_namespace(
        &mut self,
        request_id: RequestId,
        request: SubscribeNamespace,
    ) -> SubscribeNamespaceResult {
        match self.downstream() {
            Some(downstream) => downstream.subscribe_namespace(request_id, request),
            None => not_supported(),
        }
    }
    /// Asks for all tracks below a prefix.
    fn subscribe_tracks(
        &mut self,
        request_id: RequestId,
        request: SubscribeTracks,
    ) -> SubscribeTracksResult {
        match self.downstream() {
            Some(downstream) => downstream.subscribe_tracks(request_id, request),
            None => not_supported(),
        }
    }
}
