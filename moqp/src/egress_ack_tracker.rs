//! What the peer has not acknowledged yet, of streams that have ended for us.
//!
//! A draining session waits for it, because closing throws away what is still under way.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::RequestId;
use crate::object::DataStreamId;
use crate::object::DeliveryTimeouts;
use crate::transport::StreamId;
use crate::uni_stream_queue::{Lane, StreamRank};

/// A transport that does not report `Finished` must not fill our memory.
pub(crate) const MAX_PENDING: usize = 1024;

/// Streams that we ended and that the peer has not acknowledged yet. A draining
/// session waits for them, because closing throws away what is still under way.
#[derive(Debug, Default)]
pub(crate) struct EgressAckTracker {
    /// `None`: a control or request stream.
    pending: BTreeMap<StreamId, Option<SentStream>>,
}

/// A data stream that has ended for us, but may still wait in the transport.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SentStream {
    pub(crate) request_id: RequestId,
    pub(crate) data_stream_id: DataStreamId,
    /// Of the subscriber, if it is another one than that of the request.
    pub(crate) priority: Option<u8>,
    pub(crate) rank: StreamRank,
    /// Bytes that we handed to the transport.
    pub(crate) handed: u64,
    /// Those that it has accepted.
    pub(crate) written: u64,
    /// As the publisher set them.
    pub(crate) timeouts: DeliveryTimeouts,
    pub(crate) complete_at: Instant,
}

impl SentStream {
    /// The transport has not accepted all of it.
    pub(crate) fn is_busy(&self) -> bool {
        self.written < self.handed
    }

    pub(crate) fn lane(&self) -> Lane {
        (self.request_id, self.priority.map(|_| self.data_stream_id))
    }
}

impl EgressAckTracker {
    /// We sent a FIN. Returns a stream that has waited too long, if there are too
    /// many.
    pub(crate) fn on_write(
        &mut self,
        stream_id: StreamId,
        stream: Option<SentStream>,
    ) -> Option<(StreamId, Option<SentStream>)> {
        let evicted = if self.pending.len() >= MAX_PENDING {
            self.pending.pop_first()
        } else {
            None
        };
        self.pending.insert(stream_id, stream);
        evicted
    }

    /// Everything has arrived, or the peer does not want it any more.
    pub(crate) fn on_write_complete(&mut self, stream_id: StreamId) -> Option<SentStream> {
        self.pending.remove(&stream_id).flatten()
    }

    pub(crate) fn data_stream(&mut self, stream_id: StreamId) -> Option<&mut SentStream> {
        self.pending.get_mut(&stream_id)?.as_mut()
    }

    pub(crate) fn data_streams(&self) -> impl Iterator<Item = (StreamId, &SentStream)> {
        let pending = self.pending.iter();
        pending.filter_map(|(stream_id, stream)| Some((*stream_id, stream.as_ref()?)))
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }
}
