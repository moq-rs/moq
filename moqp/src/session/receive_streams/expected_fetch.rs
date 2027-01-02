//! Streams with a FETCH_HEADER that may come (11.4): the data of a FETCH, or a fill.
//!
//! The header only has a Request ID, so we remember which of our requests such a stream may still
//! come for.

use crate::RequestId;
use crate::filter::LocationFilter;
use crate::parameter::{FetchParameters, FillParameters, GroupOrder};
use crate::transport::StreamId;

/// One that may come.
#[derive(Debug, Clone, Copy)]
pub(in crate::session) struct ExpectedFetch {
    /// The request that it ends with: a FETCH, or the subscription of a fill.
    pub(super) owner: RequestId,
    /// The request that gets the objects.
    pub(super) receiver: RequestId,
    pub(super) kind: FetchKind,
    pub(super) group_order: Option<GroupOrder>,
    /// What a fill asked for. `None`: the filter of the subscription.
    pub(super) filter: Option<LocationFilter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchKind {
    Fetch,
    Fill { update: Option<RequestId> },
}

impl ExpectedFetch {
    pub(in crate::session) fn fetch(
        request_id: RequestId,
        group_order: Option<GroupOrder>,
    ) -> Self {
        Self {
            owner: request_id,
            receiver: request_id,
            kind: FetchKind::Fetch,
            group_order,
            filter: None,
        }
    }

    pub(in crate::session) fn fill(
        request_id: RequestId,
        update: Option<RequestId>,
        fill: &FillParameters,
    ) -> Self {
        Self {
            owner: request_id,
            receiver: request_id,
            kind: FetchKind::Fill { update },
            group_order: fill.group_order,
            filter: fill.filter,
        }
    }

    /// Of a FETCH that stands in for a fill.
    pub(in crate::session) fn fill_fetch(
        fetch_id: RequestId,
        subscription: RequestId,
        params: &FetchParameters,
    ) -> Self {
        Self {
            owner: fetch_id,
            receiver: subscription,
            kind: FetchKind::Fill { update: None },
            group_order: params.group_order,
            filter: params.filter,
        }
    }

    pub(super) fn is_fill_fetch(&self) -> bool {
        self.owner != self.receiver
    }
}

/// The stream with the objects of a FETCH.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::session) enum FetchData {
    #[default]
    NotBegun,
    Open(StreamId),
    Ended,
}
