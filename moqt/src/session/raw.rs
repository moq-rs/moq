//! What comes out of a session without handles.

use std::collections::VecDeque;
use std::task::Poll;

use moqp::{Event, RequestId, TrackItem};

use super::core_session::{CoreSession, is_too_far_behind};
use super::relay_session::SessionOutput;
use super::wakes::Wakes;
use crate::Error;

#[derive(Debug, Default)]
pub(crate) struct Raw {
    /// As long as the session goes on, only one, and the rest waits in the core.
    next: VecDeque<SessionOutput>,
    /// The core has refused to begin a stream.
    is_waiting: bool,
    /// There may be room now.
    has_room: bool,
}

impl Raw {
    /// Takes what comes next out of the core.
    pub(super) fn sort(&mut self, core: &mut CoreSession) {
        // Behind the rest comes the end, for which others wait than those who read this.
        while self.next.is_empty() || core.is_closed() {
            if let Some(event) = core.poll_event() {
                match event {
                    Event::Closed { .. } => self.finish(core.wakes()),
                    event => self.next.push_back(SessionOutput::Event(event)),
                }
            } else if let Some(data) = core.poll_read() {
                self.next.push_back(SessionOutput::Data(data));
            } else {
                break;
            }
        }
        if !self.next.is_empty() {
            core.wakes().event_received();
        }
    }

    pub(super) fn take_output(&mut self, core: &mut CoreSession) -> Option<SessionOutput> {
        let Some(next) = self.next.pop_front() else {
            let has_room = std::mem::take(&mut self.has_room);
            return has_room.then_some(SessionOutput::HasRoom);
        };
        self.sort(core);
        core.wake_driver(); // The peer may have waited for room.
        Some(next)
    }

    /// See `Signals::event_received`.
    pub(super) fn poll_output(
        &mut self,
        core: &mut CoreSession,
    ) -> Poll<Result<Option<SessionOutput>, Error>> {
        match self.take_output(core) {
            Some(output) => Poll::Ready(Ok(Some(output))),
            None => core.poll_no_more(),
        }
    }

    pub(super) fn write(
        &mut self,
        core: &mut CoreSession,
        request_id: RequestId,
        item: TrackItem,
    ) -> Result<(), Error> {
        let is_begin = matches!(
            item,
            TrackItem::BeginSubgroup { .. }
                | TrackItem::BeginFill { .. }
                | TrackItem::BeginFetch { .. }
        );
        let result = core.write(request_id, item);
        self.sort(core);
        // For the rest, there is an event.
        self.is_waiting |= is_begin && result.as_ref().is_err_and(is_too_far_behind);
        result
    }

    /// There may be room to begin a stream.
    pub(super) fn on_room(&mut self, wakes: &mut Wakes) {
        if std::mem::take(&mut self.is_waiting) {
            self.has_room = true;
            wakes.event_received();
        }
    }

    pub(super) fn finish(&mut self, wakes: &mut Wakes) {
        wakes.event_received();
    }

    /// What nobody has read.
    pub(super) fn into_next(self) -> VecDeque<SessionOutput> {
        self.next
    }
}
