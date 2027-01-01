//! The one way out of a session: actions for the transport, events for the application, and the
//! next timeout for the host.
//!
//! All parts write here and nowhere else, so this is the one place that makes sure that nothing
//! comes behind the end of the session.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::context::Context;
use crate::event_queue::EventQueue;
use crate::timers::{TimerId, Timers};
use crate::{
    DataStreamId, Direction, Event, FlowControlState, MoQStatsEvent, RequestId,
    SessionCloseErrorCode, StreamId, Timed, TransportAction,
};

#[derive(Debug, Default)]
pub(super) struct Output {
    actions: VecDeque<Timed<TransportAction>>,
    events: EventQueue,
    timers: Timers,
    state: State,
    /// How much waits, for `Event::Buffered`, which tells both numbers whichever of them has
    /// changed.
    unsent: usize,
    unread: usize,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Open,
    /// The transport hears nothing more from us. The application is told how everything ends.
    Ending,
    /// `Event::Closed` waits for all the others and for the data.
    Closing {
        at: Instant,
        code: SessionCloseErrorCode,
        by_peer: bool,
    },
    Closed,
}

impl Output {
    pub(super) fn is_closed(&self) -> bool {
        !matches!(self.state, State::Open)
    }

    // --- To the transport

    /// Nothing goes out behind `CloseSession`.
    pub(super) fn act(&mut self, context: &Context, action: TransportAction) {
        if !self.is_closed() {
            self.actions.push_back(Timed::new(context.now(), action));
        }
    }

    /// One control message, on the control stream or a request stream.
    pub(super) fn send_message(
        &mut self,
        context: &Context,
        stream_id: StreamId,
        message: Bytes,
        fin: bool,
    ) {
        self.emit_frame(context, Direction::Sent, stream_id, &message);
        let action = TransportAction::WriteStreamData {
            stream_id,
            data: message,
            fin,
        };
        self.act(context, action);
    }

    pub(super) fn poll_action(&mut self) -> Option<Timed<TransportAction>> {
        self.actions.pop_front()
    }

    // --- To the application

    pub(super) fn emit(&mut self, context: &Context, event: Event) {
        self.events.push(Timed::new(context.now(), event));
    }

    /// One that the application can do without. The caller has looked at `EventSettings`.
    pub(super) fn emit_optional(&mut self, context: &Context, event: Event) {
        self.events.push_optional(Timed::new(context.now(), event));
    }

    pub(super) fn emit_flow(
        &mut self,
        context: &Context,
        stream: (RequestId, DataStreamId),
        state: FlowControlState,
    ) {
        let (request_id, data_stream_id) = stream;
        let event = Event::FlowControl {
            request_id,
            data_stream_id,
            state,
        };
        self.emit(context, event);
    }

    pub(super) fn emit_frame(
        &mut self,
        context: &Context,
        direction: Direction,
        stream_id: StreamId,
        message: &Bytes,
    ) {
        if context.settings().events.frames {
            let event = Event::Frame {
                direction,
                stream_id,
                message: message.clone(),
            };
            self.emit_optional(context, event);
        }
    }

    pub(super) fn publisher_stats(
        &mut self,
        context: &Context,
        request_id: RequestId,
        event: MoQStatsEvent,
    ) {
        if context.settings().events.stats {
            self.emit_optional(context, Event::PublisherStats { request_id, event });
        }
    }

    pub(super) fn subscriber_stats(
        &mut self,
        context: &Context,
        request_id: RequestId,
        event: MoQStatsEvent,
    ) {
        if context.settings().events.stats {
            self.emit_optional(context, Event::SubscriberStats { request_id, event });
        }
    }

    /// Bytes of data that the application has written, and the transport has not accepted.
    pub(super) fn set_unsent(&mut self, bytes: usize) {
        self.unsent = bytes;
    }

    /// Bytes of data that have come, and the application has not read.
    pub(super) fn set_unread(&mut self, bytes: usize) {
        self.unread = bytes;
    }

    #[cfg(test)]
    pub(super) fn buffered(&self) -> (usize, usize) {
        (self.unsent, self.unread)
    }

    /// The buffers have reached a limit, or are empty enough again.
    pub(super) fn emit_buffered(&mut self, context: &Context) {
        if context.settings().events.stats && !self.is_closed() {
            let event = Event::Buffered {
                send: self.unsent,
                receive: self.unread,
            };
            self.emit_optional(context, event);
        }
    }

    /// `is_last`: no data waits for the application. `Event::Closed` is the last thing that it
    /// sees.
    pub(super) fn poll_event(&mut self, is_last: bool) -> Option<Timed<Event>> {
        if let Some(event) = self.events.pop() {
            return Some(event);
        }
        match self.state {
            State::Closing { at, code, by_peer } if is_last => {
                self.state = State::Closed;
                Some(Timed::new(at, Event::Closed { code, by_peer }))
            }
            _ => None,
        }
    }

    // --- To the host

    pub(super) fn arm(&mut self, context: &Context, id: TimerId, after: Duration) {
        self.arm_at(id, context.now().checked_add(after));
    }

    /// `None`: too far away for the clock, so there is no timer.
    pub(super) fn arm_at(&mut self, id: TimerId, at: Option<Instant>) {
        if !self.is_closed() {
            self.timers.arm(id, at);
        }
    }

    pub(super) fn cancel(&mut self, id: TimerId) {
        self.timers.cancel(id);
    }

    pub(super) fn is_armed(&self, id: TimerId) -> bool {
        self.timers.is_armed(id)
    }

    pub(super) fn next_timeout(&self) -> Option<Instant> {
        self.timers.next()
    }

    pub(super) fn pop_expired(&mut self, context: &Context) -> Option<TimerId> {
        self.timers.pop_expired(context.now())
    }

    // --- The end

    /// From now on, there are only events. `finish` has to follow.
    pub(super) fn end(&mut self) {
        self.state = State::Ending;
        self.timers = Timers::default();
    }

    /// The connection is gone, so nobody can carry out what waits.
    pub(super) fn drop_actions(&mut self) {
        self.actions.clear();
    }

    /// The application has been told about everything but this.
    pub(super) fn finish(&mut self, context: &Context, code: SessionCloseErrorCode, by_peer: bool) {
        self.state = State::Closing {
            at: context.now(),
            code,
            by_peer,
        };
    }
}
