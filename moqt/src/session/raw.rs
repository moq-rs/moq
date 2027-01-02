//! What comes out of a session without handles.

use std::task::Poll;

use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{ControlMessage, RequestError};
use moqp::object::TrackItem;
use moqp::{Command, Event, RequestId};
use sansio::Protocol;

use super::core_session::{CoreSession, is_too_far_behind};
use super::handles::is_request;
use super::relay::SessionOutput;
use super::wakes::Wakes;
use crate::Error;

/// Everything waits in the core, in order.
#[derive(Debug, Default)]
pub(crate) struct Raw {
    /// The core has refused to begin a stream.
    is_waiting: bool,
    /// There is room again, and nobody knows it yet.
    has_room: bool,
    /// Nobody will read any more.
    is_abandoned: bool,
}

impl Raw {
    /// Looks at what the core has after each change.
    pub(super) fn sort(&mut self, core: &mut CoreSession) {
        while self.is_abandoned
            && let Some(output) = poll_output(core)
        {
            refuse(core, output);
        }
        if core.look() {
            self.finish(core.wakes());
        }
        if core.has_output() {
            core.wakes().event_received();
        }
        // There is one who waits, for all streams together.
        if self.is_waiting && core.can_begin_stream() {
            self.is_waiting = false;
            self.has_room = true;
            core.wakes().event_received();
        }
    }

    pub(super) fn take_output(&mut self, core: &mut CoreSession) -> Option<SessionOutput> {
        if let Some(output) = poll_output(core) {
            return Some(output);
        }
        let has_room = std::mem::take(&mut self.has_room);
        has_room.then_some(SessionOutput::HasRoom)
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

    pub(super) fn finish(&mut self, wakes: &mut Wakes) {
        wakes.all_events_received();
    }

    /// Nobody reads any more, and nobody will.
    pub(super) fn abandon(&mut self) {
        self.is_abandoned = true;
    }
}

/// Events come first, so that an answer is there before the data that follows it.
fn poll_output(core: &mut CoreSession) -> Option<SessionOutput> {
    while let Some(event) = core.take(|session| session.poll_event()) {
        // `peer_setup` and the end of `next` say these two.
        if !matches!(event, Event::Setup(_) | Event::Closed { .. }) {
            return Some(SessionOutput::Event(event));
        }
    }
    core.take(|session| session.poll_read())
        .map(SessionOutput::Data)
}

/// What nobody reads. The peer should not wait for it. An error: it does not any more.
///
/// A request gets the same answer as one that comes later, which the core refuses.
fn refuse(core: &mut CoreSession, output: SessionOutput) {
    match output {
        SessionOutput::Event(Event::Control {
            request_id,
            message,
        }) if is_request(&message) => {
            let code = RequestErrorCode::GOING_AWAY;
            let error = RequestError::new(code, "the session is ending");
            core.command_quietly(Command::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            });
        }
        SessionOutput::Data(data) => core.command_quietly(Command::Cancel {
            request_id: data.request_id,
            code: Some(ResetStreamErrorCode::CANCELLED),
        }),
        _ => {}
    }
}
