//! What a session reports for statistics and for logs.

use std::time::Duration;

use crate::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use crate::object::DataStreamId;

/// Something worth counting. See [`Event::PublisherStats`](crate::Event::PublisherStats) and
/// [`Event::SubscriberStats`](crate::Event::SubscriberStats).
///
/// These reports are for metrics. An application does not need them to work correctly, and they
/// come only if [`EventSettings::stats`](crate::settings::EventSettings::stats) turns them on.
/// Latencies are the time from a request to its answer, and only the side that has made the request
/// reports them.
///
/// The names are those of the methods in moxygen's `MoQPublisherStatsCallback` and
/// `MoQSubscriberStatsCallback`, without the `on`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MoQStatsEvent {
    /// A SUBSCRIBE was accepted.
    SubscribeSuccess,
    /// A SUBSCRIBE was refused.
    SubscribeError(RequestErrorCode),
    /// How long the answer to a SUBSCRIBE has taken.
    SubscribeLatency(Duration),
    /// A subscription has begun. Reserved: a session does not report it yet.
    SubscriptionBegin,
    /// A subscription has ended. Reserved: a session does not report it yet.
    SubscriptionEnd,
    /// The subscriber has ended a subscription. Reserved: a session does not report it yet.
    Unsubscribe,
    /// A FETCH was accepted.
    FetchSuccess,
    /// A FETCH was refused.
    FetchError(RequestErrorCode),
    /// How long the answer to a FETCH has taken.
    FetchLatency(Duration),
    /// The stream of a FETCH or a fill has begun.
    FetchBegin,
    /// The stream of a FETCH or a fill has ended.
    FetchEnd,
    /// This side has sent a PUBLISH.
    Publish,
    /// This side has accepted a PUBLISH.
    PublishOk,
    /// The peer has accepted a PUBLISH.
    PublishSuccess,
    /// A PUBLISH was refused.
    PublishError(RequestErrorCode),
    /// How long the answer to a PUBLISH has taken.
    PublishLatency(Duration),
    /// A subscription has ended with PUBLISH_DONE.
    PublishDone(PublishDoneStatusCode),
    /// A PUBLISH_NAMESPACE was accepted.
    PublishNamespaceSuccess,
    /// A PUBLISH_NAMESPACE was refused.
    PublishNamespaceError(RequestErrorCode),
    /// How long the answer to a PUBLISH_NAMESPACE has taken.
    PublishNamespaceLatency(Duration),
    /// A PUBLISH_NAMESPACE has ended, by whoever has made it.
    PublishNamespaceDone,
    /// A PUBLISH_NAMESPACE has ended, by whoever has accepted it.
    PublishNamespaceCancel,
    /// A SUBSCRIBE_NAMESPACE was accepted.
    SubscribeNamespaceSuccess,
    /// A SUBSCRIBE_NAMESPACE was refused.
    SubscribeNamespaceError(RequestErrorCode),
    /// A SUBSCRIBE_NAMESPACE has ended, by whoever has made it.
    UnsubscribeNamespace,
    /// A SUBSCRIBE_TRACKS was accepted.
    SubscribeTracksSuccess,
    /// A SUBSCRIBE_TRACKS was refused.
    SubscribeTracksError(RequestErrorCode),
    /// A TRACK_STATUS was answered, whatever the answer was.
    TrackStatus,
    /// A REQUEST_UPDATE has arrived.
    RequestUpdate,
    /// The stream of a subgroup has begun.
    SubscriptionStreamOpened {
        /// The stream.
        data_stream_id: DataStreamId,
    },
    /// The stream of a subgroup has ended.
    SubscriptionStreamClosed {
        /// The stream.
        data_stream_id: DataStreamId,
    },
    /// A stream has ended early.
    SubgroupReset {
        /// The stream.
        data_stream_id: DataStreamId,
        /// The reason.
        code: ResetStreamErrorCode,
    },
    /// A datagram was thrown away: too large, too late, or without room for it.
    DatagramDropped,
}

/// Which way a message went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Direction {
    /// From this side to the peer.
    Sent,
    /// From the peer to this side.
    Received,
}
