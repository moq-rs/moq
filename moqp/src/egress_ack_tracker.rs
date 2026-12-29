use std::collections::BTreeSet;

use crate::StreamId;

/// A transport that does not report `Finished` must not fill our memory.
const MAX_PENDING: usize = 1024;

/// Streams that we ended and that the peer has not acknowledged yet. A draining
/// session waits for them, because closing throws away what is still under way.
#[derive(Debug, Default)]
pub(crate) struct EgressAckTracker {
    pending: BTreeSet<StreamId>,
}

impl EgressAckTracker {
    /// We sent a FIN.
    pub(crate) fn on_write(&mut self, stream_id: StreamId) {
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_first();
        }
        self.pending.insert(stream_id);
    }

    /// Everything has arrived, or the peer does not want it any more.
    pub(crate) fn on_write_complete(&mut self, stream_id: StreamId) {
        self.pending.remove(&stream_id);
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }
}
