//! Items that wait, and how much that is.

use std::collections::VecDeque;

use moqp::object::TrackItem;

/// The only one who counts the bytes is the queue itself, so they are right wherever its items go.
#[derive(Debug, Default)]
pub(crate) struct ItemQueue {
    items: VecDeque<TrackItem>,
    bytes: usize,
}

impl ItemQueue {
    pub(crate) fn push(&mut self, item: TrackItem) {
        self.bytes += item.buffered_size();
        self.items.push_back(item);
    }

    pub(crate) fn pop(&mut self) -> Option<TrackItem> {
        let item = self.items.pop_front()?;
        self.bytes -= item.buffered_size();
        Some(item)
    }

    /// Everything. The queue is empty then.
    pub(crate) fn take(&mut self) -> VecDeque<TrackItem> {
        std::mem::take(self).items
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// As [`TrackItem::buffered_size`] counts them.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// The same, from the items themselves.
    #[cfg(test)]
    pub(crate) fn counted_bytes(&self) -> usize {
        self.items.iter().map(TrackItem::buffered_size).sum()
    }
}
