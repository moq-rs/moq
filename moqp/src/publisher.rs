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
pub trait Publisher {
    fn subscribe(&mut self, _: RequestId, _: SubscribeRequest) -> SubscribeResult {
        not_supported()
    }
    fn fetch(&mut self, _: RequestId, _: Fetch) -> FetchResult {
        not_supported()
    }
    fn track_status(&mut self, _: RequestId, _: TrackStatus) -> TrackStatusResult {
        not_supported()
    }
    fn subscribe_namespace(
        &mut self,
        _: RequestId,
        _: SubscribeNamespace,
    ) -> SubscribeNamespaceResult {
        not_supported()
    }
    fn subscribe_tracks(&mut self, _: RequestId, _: SubscribeTracks) -> SubscribeTracksResult {
        not_supported()
    }
}
