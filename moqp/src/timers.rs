//! All timers of a session.
//!
//! The session has no clock. It says when it wants to be called again, and the caller waits.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use crate::RequestId;
use crate::object::DataStreamId;
use crate::transport::StreamId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum TimerId {
    /// Both SETUPs have to be through.
    Setup,
    /// A control stream has ended, so the session should end as well.
    ControlStreamEnded,
    /// `None`: the GOAWAY was for the whole session.
    Goaway(Option<RequestId>),
    /// The peer has opened a stream for a request, and the request is not complete.
    Request(StreamId),
    /// Nobody has told us which track this data stream belongs to.
    UnknownAlias(StreamId),
    /// Too many data streams wait for an application that does not read.
    UnreadStreams,
    /// PUBLISH_DONE is there, but some of its streams may still come.
    PublishDoneStreamCount(RequestId),
    /// The same for the data of a FETCH that has its answer.
    FetchData(RequestId),
    /// A joining FETCH of the peer waits for its subscription.
    JoiningFetch(StreamId),
    /// The data of a stream that we write is too old.
    DataStream(RequestId, DataStreamId),
    /// The same after its FIN, until the peer has acknowledged it.
    Delivery(StreamId),
    /// Everything has ended, but the peer may not have received it yet.
    DrainFlush,
}

/// All timers of a session, in one ordered set.
#[derive(Debug, Default)]
pub(crate) struct Timers {
    order: BTreeSet<(Instant, TimerId)>,
    armed: HashMap<TimerId, Instant>,
}

impl Timers {
    /// Replaces a timer with the same ID. `None`, for a time that is too far
    /// away for the clock: no timer.
    pub(crate) fn arm(&mut self, id: TimerId, at: Option<Instant>) {
        if self.armed.get(&id).copied() == at {
            return;
        }
        self.cancel(id);
        if let Some(at) = at {
            self.armed.insert(id, at);
            self.order.insert((at, id));
        }
    }

    pub(crate) fn cancel(&mut self, id: TimerId) {
        if let Some(at) = self.armed.remove(&id) {
            self.order.remove(&(at, id));
        }
    }

    pub(crate) fn is_armed(&self, id: TimerId) -> bool {
        self.armed.contains_key(&id)
    }

    #[cfg(test)]
    pub(crate) fn armed(&self) -> impl Iterator<Item = TimerId> {
        self.armed.keys().copied()
    }

    pub(crate) fn next(&self) -> Option<Instant> {
        self.order.first().map(|(at, _)| *at)
    }

    pub(crate) fn pop_expired(&mut self, now: Instant) -> Option<TimerId> {
        let (at, id) = *self.order.first()?;
        if at > now {
            return None;
        }
        self.cancel(id);
        Some(id)
    }
}
