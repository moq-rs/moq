use std::task::Poll;

use crate::{
    Fetch, FetchError, FetchOk, RequestError, RequestErrorCode, RequestId, SubscribeError,
    SubscribeNamespace, SubscribeNamespaceError, SubscribeNamespaceOk, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksError, SubscribeTracksOk, TrackStatus,
    TrackStatusError, TrackStatusOk,
};

// `Pending`: the answer follows, as a `ControlMessage`.
pub type SubscribeResult = Result<Poll<SubscribeOk>, SubscribeError>;
pub type FetchResult = Result<Poll<FetchOk>, FetchError>;
pub type TrackStatusResult = Result<Poll<TrackStatusOk>, TrackStatusError>;
pub type SubscribeNamespaceResult = Result<Poll<SubscribeNamespaceOk>, SubscribeNamespaceError>;
pub type SubscribeTracksResult = Result<Poll<SubscribeTracksOk>, SubscribeTracksError>;

pub(crate) fn not_supported<T>() -> Result<T, RequestError> {
    Err(RequestError::new(
        RequestErrorCode::NOT_SUPPORTED,
        "unimplemented",
    ))
}

/// Whoever can be asked for tracks: an application, a relay, or a session,
/// which passes the request to its peer.
///
/// A filter has a `downstream`, and implements only the methods that it changes.
pub trait Publisher {
    /// Who gets the requests that this one does not serve itself. `None`: they are refused.
    fn downstream(&mut self) -> Option<&mut dyn Publisher> {
        None
    }

    fn subscribe(&mut self, request_id: RequestId, request: SubscribeRequest) -> SubscribeResult {
        match self.downstream() {
            Some(downstream) => downstream.subscribe(request_id, request),
            None => not_supported(),
        }
    }
    fn fetch(&mut self, request_id: RequestId, request: Fetch) -> FetchResult {
        match self.downstream() {
            Some(downstream) => downstream.fetch(request_id, request),
            None => not_supported(),
        }
    }
    fn track_status(&mut self, request_id: RequestId, request: TrackStatus) -> TrackStatusResult {
        match self.downstream() {
            Some(downstream) => downstream.track_status(request_id, request),
            None => not_supported(),
        }
    }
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
