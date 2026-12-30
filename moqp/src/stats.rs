use std::time::Duration;

use crate::{DataStreamId, PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};

/// In place of moxygen's `MoQPublisherStatsCallback` and
/// `MoQSubscriberStatsCallback`, with one variant per method:
/// `onSubscribeSuccess` is `SubscribeSuccess`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MoQStatsEvent {
    SubscribeSuccess,
    SubscribeError(RequestErrorCode),
    SubscribeLatency(Duration),
    SubscriptionBegin,
    SubscriptionEnd,
    Unsubscribe,
    FetchSuccess,
    FetchError(RequestErrorCode),
    FetchLatency(Duration),
    FetchBegin,
    FetchEnd,
    Publish,
    PublishOk,
    PublishSuccess,
    PublishError(RequestErrorCode),
    PublishLatency(Duration),
    PublishDone(PublishDoneStatusCode),
    PublishNamespaceSuccess,
    PublishNamespaceError(RequestErrorCode),
    PublishNamespaceLatency(Duration),
    PublishNamespaceDone,
    PublishNamespaceCancel,
    SubscribeNamespaceSuccess,
    SubscribeNamespaceError(RequestErrorCode),
    UnsubscribeNamespace,
    SubscribeTracksSuccess,
    SubscribeTracksError(RequestErrorCode),
    TrackStatus,
    RequestUpdate,
    SubscriptionStreamOpened {
        data_stream_id: DataStreamId,
    },
    SubscriptionStreamClosed {
        data_stream_id: DataStreamId,
    },
    SubgroupReset {
        data_stream_id: DataStreamId,
        code: ResetStreamErrorCode,
    },
    DatagramDropped,
}
