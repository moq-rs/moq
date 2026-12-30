//! The timers of the relay.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// All timers of the relay, in one ordered set.
#[derive(Debug)]
pub(crate) struct Timers<T> {
    order: BTreeSet<(Instant, T)>,
    armed: BTreeMap<T, Instant>,
}

impl<T> Default for Timers<T> {
    fn default() -> Self {
        Self {
            order: BTreeSet::new(),
            armed: BTreeMap::new(),
        }
    }
}

impl<T: Copy + Ord> Timers<T> {
    /// Replaces a timer with the same ID. `None`: no timer.
    pub(crate) fn arm(&mut self, id: T, at: Option<Instant>) {
        if let Some(at) = self.armed.remove(&id) {
            self.order.remove(&(at, id));
        }
        if let Some(at) = at {
            self.armed.insert(id, at);
            self.order.insert((at, id));
        }
    }

    pub(crate) fn next(&self) -> Option<Instant> {
        self.order.first().map(|(at, _)| *at)
    }

    pub(crate) fn pop_expired(&mut self, now: Instant) -> Option<T> {
        let (at, id) = *self.order.first()?;
        if at > now {
            return None;
        }
        self.arm(id, None);
        Some(id)
    }
}
