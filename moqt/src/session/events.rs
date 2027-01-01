//! What waits until the application takes it out of `MoQTSession::next_event`.

use std::collections::VecDeque;

use moqp::{ControlMessage, Event};

/// So many wait. The core has the same limits for optional events.
const MAX_EVENTS: usize = 1024;

/// The same, in bytes of `Event::Frame`.
const MAX_BYTES: usize = 1 << 20;

/// What `MoQTSession::next_event` returns.
#[derive(Debug, Default)]
pub(crate) struct Events {
    queue: VecDeque<Event>,
    bytes: usize,
    lost: u64,
}

fn is_optional(event: &Event) -> bool {
    matches!(
        event,
        Event::Frame { .. }
            | Event::Delivered { .. }
            | Event::PublisherStats { .. }
            | Event::SubscriberStats { .. }
            | Event::Buffered { .. }
            | Event::Control {
                // The peer can send any number of them, and a later one says more.
                message: ControlMessage::PublishStateNotify(_),
                ..
            }
    )
}

fn size(event: &Event) -> usize {
    match event {
        Event::Frame { message, .. } => message.len(),
        _ => 0,
    }
}

impl Events {
    /// If too many wait, the oldest ones go. Those that are not optional stay as long as
    /// there are others.
    pub(super) fn push(&mut self, event: Event) {
        if let Event::Lost { count } = event {
            self.lost += count;
            return;
        }
        self.bytes += size(&event);
        self.queue.push_back(event);
        while self.queue.len() > MAX_EVENTS || self.bytes > MAX_BYTES {
            let oldest = self.queue.iter().position(is_optional).unwrap_or(0);
            let Some(event) = self.queue.remove(oldest) else {
                break;
            };
            self.bytes -= size(&event);
            self.lost += 1;
        }
    }

    pub(super) fn pop(&mut self) -> Option<Event> {
        if self.lost > 0 {
            let count = std::mem::take(&mut self.lost);
            return Some(Event::Lost { count });
        }
        let event = self.queue.pop_front()?;
        self.bytes -= size(&event);
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use moqp::RequestId;

    use super::*;

    fn cancel(id: u64) -> Event {
        let request_id = RequestId::Local(id);
        Event::Cancel {
            request_id,
            code: None,
        }
    }

    #[test]
    fn what_is_optional_goes_first() {
        let mut events = Events::default();
        events.push(cancel(0));
        let buffered = |receive| Event::Buffered { send: 0, receive };
        for receive in 0..MAX_EVENTS {
            events.push(buffered(receive));
        }
        assert_eq!(events.pop(), Some(Event::Lost { count: 1 }));
        assert_eq!(events.pop(), Some(cancel(0)));
        assert_eq!(events.pop(), Some(buffered(1)));
    }

    #[test]
    fn there_is_a_limit_for_everything() {
        let mut events = Events::default();
        for id in 0..MAX_EVENTS as u64 + 5 {
            events.push(cancel(id));
        }
        events.push(Event::Lost { count: 2 });
        assert_eq!(events.pop(), Some(Event::Lost { count: 7 }));
        assert_eq!(events.pop(), Some(cancel(5)));
        assert_eq!(events.queue.len(), MAX_EVENTS - 1);
    }
}
