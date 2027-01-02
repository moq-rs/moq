//! The one way out of a session: actions for the transport, events for the application, and the
//! next timeout for the host.
//!
//! All parts write here and nowhere else, so this is the one place that makes sure that nothing
//! comes behind the end of the session.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::context::Context;
use crate::code::SessionCloseErrorCode;
use crate::event_queue::EventQueue;
use crate::message::ControlMessage;
use crate::object::DataStreamId;
use crate::stats::{Direction, MoQStatsEvent};
use crate::timers::{TimerId, Timers};
use crate::transport::{FlowControlState, StreamId, TransportAction};
use crate::{Event, Ready, RequestId, Timed};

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
    undecoded: usize,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Open,
    /// The transport hears nothing more from us. The application is told how everything ends.
    Ending,
    /// In order, `Event::Closed` waits for all the others and for the data.
    Closed {
        at: Instant,
        code: SessionCloseErrorCode,
        by_peer: bool,
        is_polled: bool,
    },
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

    pub(super) fn has_actions(&self) -> bool {
        !self.actions.is_empty()
    }

    // --- To the application

    pub(super) fn emit(&mut self, context: &Context, event: Event) {
        let owner = match &event {
            Event::Control {
                message: ControlMessage::RequestUpdate(update),
                ..
            } => Some(update.existing_request_id),
            Event::Control { request_id, .. }
            | Event::Cancel { request_id, .. }
            | Event::FlowControl { request_id, .. }
            | Event::DeliveryCancelled { request_id, .. } => Some(*request_id),
            _ => None,
        };
        self.events.push(Timed::new(context.now(), event), owner);
    }

    /// `owner`: the request that the event belongs to, if it names another one.
    pub(super) fn emit_to(&mut self, context: &Context, owner: RequestId, event: Event) {
        let event = Timed::new(context.now(), event);
        self.events.push(event, Some(owner));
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

    /// Bytes of objects that are not complete enough to be read.
    pub(super) fn set_undecoded(&mut self, bytes: usize) {
        self.undecoded = bytes;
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
                undecoded: self.undecoded,
            };
            self.emit_optional(context, event);
        }
    }

    /// `is_last`: no data waits for the application. `Event::Closed` is the last thing that it
    /// sees.
    ///
    /// With the request that it belongs to.
    pub(super) fn poll_event(
        &mut self,
        is_last: bool,
    ) -> Option<(Option<RequestId>, Timed<Event>)> {
        if let Some(event) = self.events.pop() {
            return Some(event);
        }
        if let State::Closed { at, is_polled, .. } = &mut self.state
            && is_last
            && !std::mem::replace(is_polled, true)
        {
            let at = *at;
            return self.closed().map(|closed| (None, Timed::new(at, closed)));
        }
        None
    }

    /// Whether an event is there, or the end that nobody has seen.
    pub(super) fn has_output(&self) -> bool {
        let is_unseen = matches!(
            self.state,
            State::Closed {
                is_polled: false,
                ..
            }
        );
        is_unseen || !self.events.is_empty()
    }

    // --- The same by request

    pub(super) fn poll_ready(&mut self) -> Option<Ready> {
        self.events.pop_ready()
    }

    /// `Err`: this request is over already.
    pub(super) fn poll_request(&mut self) -> Option<Result<Timed<Event>, RequestId>> {
        self.events.pop_opening()
    }

    pub(super) fn poll_session_event(&mut self) -> Option<Timed<Event>> {
        self.events.pop_common()
    }

    pub(super) fn poll_request_event(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        self.events.pop_signal(request_id)
    }

    pub(super) fn poll_request_update(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        self.events.pop_update(request_id)
    }

    /// Returns the events that the application does not see.
    pub(super) fn discard(&mut self, request_id: RequestId) -> Vec<Timed<Event>> {
        self.events.discard(request_id)
    }

    /// `false`: there were none.
    pub(super) fn drop_dead_updates(&mut self) -> bool {
        self.events.drop_dead_updates()
    }

    /// So many events wait that the peer has to wait too.
    pub(super) fn is_full_of_events(&self) -> bool {
        self.events.is_full()
    }

    pub(super) fn has_events(&self, request_id: RequestId) -> bool {
        self.events.has_events(request_id)
    }

    /// Whether a request of the peer waits that the application has not seen.
    pub(super) fn has_new_requests(&self) -> bool {
        self.events.has_openings()
    }

    #[cfg(test)]
    pub(super) fn waiting_events(&self) -> usize {
        self.events.len()
    }

    #[cfg(test)]
    pub(super) fn set_max_events(&mut self, max: usize) {
        self.events.set_max_events(max);
    }

    pub(super) fn on_request_ended(&mut self, request_id: RequestId) {
        self.events.on_request_ended(request_id);
    }

    pub(super) fn closed(&self) -> Option<Event> {
        match self.state {
            State::Closed { code, by_peer, .. } => Some(Event::Closed { code, by_peer }),
            State::Open | State::Ending => None,
        }
    }

    #[cfg(test)]
    pub(super) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        self.events.leftovers()
    }

    #[cfg(test)]
    pub(super) fn check(&self) {
        self.events.check();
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

    #[cfg(test)]
    pub(super) fn timers(&self) -> impl Iterator<Item = TimerId> {
        self.timers.armed()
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
        self.state = State::Closed {
            at: context.now(),
            code,
            by_peer,
            is_polled: false,
        };
    }
}
