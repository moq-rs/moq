//! What the transport lets us send: how many streams we may open, and how large a datagram may be.

use crate::transport::StreamId;

#[derive(Debug, Default)]
pub(super) struct StreamCredit {
    /// Of the streams that we open, of both kinds.
    next_stream_id: u64,
    uni: u64,
    bidi: u64,
    /// `None`: no datagram can go out.
    max_datagram_size: Option<usize>,
}

impl StreamCredit {
    pub(super) fn add_uni(&mut self, additional: u64) {
        self.uni = self.uni.saturating_add(additional);
    }

    pub(super) fn add_bidi(&mut self, additional: u64) {
        self.bidi = self.bidi.saturating_add(additional);
    }

    /// How many unidirectional streams may still be opened.
    pub(super) fn uni(&self) -> u64 {
        self.uni
    }

    /// Takes the credit for a stream, and gives it a name. `None`: there is no credit.
    pub(super) fn open_uni(&mut self) -> Option<StreamId> {
        self.uni = self.uni.checked_sub(1)?;
        Some(self.next_stream_id())
    }

    pub(super) fn open_bidi(&mut self) -> Option<StreamId> {
        self.bidi = self.bidi.checked_sub(1)?;
        Some(self.next_stream_id())
    }

    fn next_stream_id(&mut self) -> StreamId {
        let stream_id = StreamId::Local(self.next_stream_id);
        self.next_stream_id += 1;
        stream_id
    }

    pub(super) fn set_max_datagram_size(&mut self, size: Option<usize>) {
        self.max_datagram_size = size;
    }

    pub(super) fn fits_datagram(&self, len: usize) -> bool {
        self.max_datagram_size.is_some_and(|size| len <= size)
    }
}
