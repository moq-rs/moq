//! The output for the application, in order or by request. Both take from the same queues.

use super::MoQSession;
use crate::message::Setup;
use crate::{Event, Ready, RequestId, Timed, TrackData};

/// # Output by request
///
/// `poll_event` and `poll_read` give everything in the order in which it happened. That is right
/// for a host that handles all requests in one place. If each request has an owner of its own, the
/// host can take the output of each one apart, so that one that is slow does not hold up the
/// others:
///
/// 1. After each input, call [`poll_ready`](Self::poll_ready) until it returns `None`, and wake
///    those who wait.
/// 2. Each of them takes what is its own, with one of the other methods here. That may let more
///    input through, so look again at what is ready, and at the
///    [actions](Self::has_actions) for the transport.
///
/// The output is the same, and so are the limits. A host picks one of the two ways and stays with
/// it. Events and data of one request are two queues, as they are in order, so take the events
/// first: a subscription may have been accepted and ended at once.
impl MoQSession {
    /// What has something to take since the last time that it was empty or reported here.
    ///
    /// A request of the peer is only named here after it was taken with
    /// [`poll_request`](Self::poll_request).
    ///
    /// [`Ready::Request`] and [`Ready::SessionEvent`] belong to nobody, so any number of tasks may
    /// wait for them. If one has taken something and more is left, they come again. So it is enough
    /// to wake one task each time.
    pub fn poll_ready(&mut self) -> Option<Ready> {
        if self.output.drop_dead_updates() {
            self.on_room_for_events(None);
        }
        let ready = self.output.poll_ready();
        ready.or_else(|| self.receive.poll_ready().map(Ready::Data))
    }

    /// The oldest request of the peer that was not taken yet.
    ///
    /// One that has ended in the meantime does not come at all, and neither does anything else of
    /// it.
    pub fn poll_request(&mut self) -> Option<Timed<Event>> {
        loop {
            match self.output.poll_request()? {
                Ok(event) => {
                    self.on_event_taken(None, &event);
                    return Some(event);
                }
                Err(request_id) => self.on_room_for_events(Some(request_id)),
            }
        }
    }

    /// The next event that belongs to no request: a GOAWAY of the session, the SETUP, or one of the
    /// optional events, also if that names a request.
    ///
    /// [`Event::Closed`] is not among them. For that, there is [`closed`](Self::closed).
    pub fn poll_session_event(&mut self) -> Option<Timed<Event>> {
        let event = self.output.poll_session_event()?;
        self.on_event_taken(None, &event);
        Some(event)
    }

    /// The next event of a request, but for the request itself and for updates of it.
    ///
    /// The answer to an update that this side has sent is an event of the request that it updates,
    /// and has the ID of the update in it. So it keeps its place among the other events of the
    /// request.
    pub fn poll_request_event(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        let event = self.output.poll_request_event(request_id)?;
        self.on_event_taken(Some(request_id), &event);
        Some(event)
    }

    /// The next REQUEST_UPDATE that the peer has sent for a request.
    ///
    /// Those that nobody can answer any more do not come.
    pub fn poll_request_update(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        loop {
            let event = self.output.poll_request_update(request_id)?;
            let can_be_answered = match &event.message {
                Event::Control { request_id, .. } => {
                    self.requests.updated_by(*request_id).is_some()
                }
                _ => false,
            };
            self.on_event_taken(Some(request_id), &event);
            if can_be_answered {
                return Some(event);
            }
        }
    }

    /// The next item of data of a request.
    pub fn poll_request_data(&mut self, request_id: RequestId) -> Option<Timed<TrackData>> {
        self.receive
            .next_data_of(&self.context, &mut self.output, request_id)
    }

    /// Throws away everything that waits for a request, for which nobody is left.
    ///
    /// This does not end the request. While it goes on, there can be more.
    pub fn discard(&mut self, request_id: RequestId) {
        for event in self.output.discard(request_id) {
            self.note_cancelled(&event);
        }
        self.on_room_for_events(Some(request_id));
        self.receive
            .discard_data(&self.context, &mut self.output, request_id);
    }

    /// Returns `true` if [`poll_event`](sansio::Protocol::poll_event) or
    /// [`poll_read`](sansio::Protocol::poll_read) has something, for a host that takes the output in
    /// order.
    pub fn has_output(&self) -> bool {
        self.output.has_output() || self.receive.has_data()
    }

    /// [`Event::Closed`] as soon as the session has ended, also if something else still waits.
    pub fn closed(&self) -> Option<Event> {
        self.output.closed()
    }

    /// What the peer has sent in its SETUP. `None`: it has not arrived.
    pub fn peer_setup(&self) -> Option<&Setup> {
        self.control.peer_setup()
    }

    /// Returns `true` if there is room to begin a stream with data, for a host whose write has failed
    /// with [`TooFarBehind`](crate::MoQPublishError::TooFarBehind).
    ///
    /// Nothing else says so, because there is no stream yet that an
    /// [`Event::FlowControl`] could name. So look here after each input and each timeout, and after
    /// a stream was reset, as long as somebody waits.
    pub fn can_begin_stream(&self) -> bool {
        self.send.check_room_for_stream(&self.context).is_ok()
    }

    /// Returns `true` if there is something for the transport, so that `poll_write` has to be
    /// called.
    pub fn has_actions(&self) -> bool {
        self.output.has_actions() || self.send.may_open()
    }

    /// `request_id`: the request that it belongs to.
    pub(super) fn on_event_taken(&mut self, request_id: Option<RequestId>, event: &Timed<Event>) {
        self.note_cancelled(event);
        self.on_room_for_events(request_id);
    }

    /// From now on, the application knows that the stream has ended.
    fn note_cancelled(&mut self, event: &Timed<Event>) {
        if let Event::DeliveryCancelled {
            request_id,
            data_stream_id,
            ..
        } = &event.message
        {
            self.send.on_cancel_polled((*request_id, *data_stream_id));
        }
    }

    // --- The limit for events

    /// While too many events wait, each request can only add one.
    pub(super) fn must_wait_for_events(&self, request_id: RequestId) -> bool {
        self.output.is_full_of_events() && self.output.has_events(request_id)
    }

    /// The same for new requests of the peer: only one of them waits for the application. If the
    /// session is ending, they are refused, so there is no event.
    pub(super) fn may_admit_request(&self) -> bool {
        !self.output.is_full_of_events()
            || !self.output.has_new_requests()
            || self.control.is_draining()
    }

    /// Fewer events wait than before. `request_id`: one of this request is gone.
    fn on_room_for_events(&mut self, request_id: Option<RequestId>) {
        if self.output.is_closed() {
            return;
        }
        if !self.output.is_full_of_events() {
            for request_id in self.requests.take_held() {
                self.read_held_request(request_id);
            }
        } else if let Some(request_id) = request_id
            && self.requests.is_held(request_id)
        {
            self.read_held_request(request_id);
        }
        self.admit_requests();
    }

    fn read_held_request(&mut self, request_id: RequestId) {
        self.requests.release(request_id);
        let request = self.requests.get(request_id);
        if let Some(stream_id) = request.and_then(|request| request.stream.stream_id()) {
            self.read_request_stream(stream_id, false);
        }
    }

    /// In the order in which they came.
    pub(super) fn admit_requests(&mut self) {
        while self.control.is_setup_complete()
            && self.may_admit_request()
            && let Some(early) = self.peer_streams.take_first_early()
        {
            self.read_early_stream(early);
        }
    }
}
