//! Which Request IDs the peer has used (section 6.4.2.1).
//!
//! Each of them may come only once, but they can come in any order. So this keeps ranges, not
//! single IDs, and a long session takes no more memory than a short one.

use std::collections::BTreeMap;

/// Gaps between the IDs that we remember.
const MAX_GAPS: usize = 1024;

/// Which Request IDs the peer has used (6.4.2.1). They arrive out of order,
/// because each one comes on a stream of its own.
#[derive(Debug)]
pub(crate) struct PeerRequestIds {
    /// Ranges of used IDs, by their first one, to one step past their last one.
    /// In steps, without the parity: ID 5 is step 2.
    used: BTreeMap<u64, u64>,
    parity: u64,
}

impl PeerRequestIds {
    pub(crate) fn new(first: u64) -> Self {
        Self {
            used: BTreeMap::new(),
            parity: first,
        }
    }

    /// `false`: it has the parity of our own IDs, or was used before.
    pub(crate) fn insert(&mut self, id: u64) -> bool {
        if id % 2 != self.parity {
            return false;
        }
        let step = id / 2;
        let mut start = step;
        let mut end = step + 1;
        if let Some((&before, &before_end)) = self.used.range(..=step).next_back() {
            if step < before_end {
                return false;
            }
            if step == before_end {
                start = before;
            }
        }
        if let Some(after_end) = self.used.remove(&end) {
            end = after_end;
        }
        self.used.insert(start, end);
        if self.used.len() > MAX_GAPS {
            self.close_first_gap();
        }
        true
    }

    /// The peer counts up without gaps, so an ID that is missing for so long
    /// will not come any more. It counts as used, like all below it.
    fn close_first_gap(&mut self) {
        self.used.pop_first();
        if let Some((_, end)) = self.used.pop_first() {
            self.used.insert(0, end);
        }
    }

    /// The peer may still use it.
    pub(crate) fn may_come(&self, id: u64) -> bool {
        let step = id / 2;
        let before = self.used.range(..=step).next_back();
        id % 2 == self.parity && before.is_none_or(|(_, end)| *end <= step)
    }

    /// Above all that were used.
    pub(crate) fn next(&self) -> u64 {
        let next = self.used.last_key_value().map_or(0, |(_, end)| *end);
        next.saturating_mul(2).saturating_add(self.parity)
    }
}
