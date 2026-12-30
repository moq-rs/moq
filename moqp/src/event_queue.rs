//! The events that wait for the application.
//!
//! Those that it needs are always kept. Optional ones have a limit, so that an application that
//! does not read them loses some, instead of all its memory.

use std::collections::VecDeque;

use crate::{Event, Timed};

/// Optional events that wait at most.
pub(crate) const MAX_OPTIONAL_EVENTS: usize = 1024;
/// Bytes of the messages in them at most.
pub(crate) const MAX_OPTIONAL_BYTES: usize = 1 << 20;

/// Events in the order in which they happened. An application that does not read
/// optional ones fast enough loses the oldest of them, and never another one.
#[derive(Debug, Default)]
pub(crate) struct EventQueue {
    /// Of the next event.
    number: u64,
    events: VecDeque<(u64, Timed<Event>)>,
    optional: VecDeque<(u64, Timed<Event>)>,
    optional_bytes: usize,
    lost: u64,
}

impl EventQueue {
    pub(crate) fn push(&mut self, event: Timed<Event>) {
        self.events.push_back((self.number, event));
        self.number += 1;
    }

    pub(crate) fn push_optional(&mut self, event: Timed<Event>) {
        self.optional_bytes += bytes_of(&event.message);
        self.optional.push_back((self.number, event));
        self.number += 1;
        while self.optional.len() > MAX_OPTIONAL_EVENTS || self.optional_bytes > MAX_OPTIONAL_BYTES
        {
            self.pop_optional();
            self.lost += 1;
        }
    }

    pub(crate) fn pop(&mut self) -> Option<Timed<Event>> {
        let number = |queue: &VecDeque<(u64, _)>| queue.front().map(|(number, _)| *number);
        let optional_first = match (number(&self.events), number(&self.optional)) {
            (Some(event), Some(optional)) => optional < event,
            (event, _) => event.is_none(),
        };
        if !optional_first {
            return self.events.pop_front().map(|(_, event)| event);
        }
        // The lost ones were older than the oldest that is left.
        if self.lost > 0 {
            let now = self.optional.front()?.1.now;
            let count = std::mem::take(&mut self.lost);
            return Some(Timed::new(now, Event::Lost { count }));
        }
        self.pop_optional()
    }

    fn pop_optional(&mut self) -> Option<Timed<Event>> {
        let (_, event) = self.optional.pop_front()?;
        self.optional_bytes -= bytes_of(&event.message);
        Some(event)
    }
}

fn bytes_of(event: &Event) -> usize {
    match event {
        Event::Frame { message, .. } => message.len(),
        _ => 0,
    }
}
