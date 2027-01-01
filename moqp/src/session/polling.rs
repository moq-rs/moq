//! The output for the application, in order or by request. Both take from the same queues.

use super::MoQSession;
use crate::{Event, Ready, RequestId, Setup, Timed, TrackData};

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
/// it.
impl MoQSession {
    /// What has something to take since the last time that it was empty or reported here.
    ///
    /// What belongs to a request of the peer comes after the request itself was taken with
    /// [`poll_request`](Self::poll_request).
    pub fn poll_ready(&mut self) -> Option<Ready> {
        if let Some(ready) = self.output.poll_ready() {
            return Some(ready);
        }
        loop {
            let request_id = self.receive.poll_ready()?;
            if !self.output.hold_data(request_id) {
                return Some(Ready::Data(request_id));
            }
        }
    }

    /// The oldest request of the peer that was not taken yet.
    ///
    /// One that has ended in the meantime does not come at all, and neither does anything else of
    /// it.
    pub fn poll_request(&mut self) -> Option<Timed<Event>> {
        loop {
            match self.output.poll_request()? {
                Ok(event) => return Some(event),
                Err(request_id) => self.discard(request_id),
            }
        }
    }

    /// The next event that belongs to no request: a GOAWAY of the session, the SETUP, or one of the
    /// optional events, also if that names a request.
    ///
    /// [`Event::Closed`] is not among them. For that, there is [`closed`](Self::closed).
    pub fn poll_session_event(&mut self) -> Option<Timed<Event>> {
        self.output.poll_session_event()
    }

    /// The next event of a request, but for the request itself and for updates of it.
    ///
    /// The answer to an update that this side has sent is an event of the request that it updates,
    /// and has the ID of the update in it. So it keeps its place among the other events of the
    /// request.
    pub fn poll_request_event(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        let event = self.output.poll_request_event(request_id);
        self.note_polled(event.as_ref());
        event
    }

    /// The next REQUEST_UPDATE that the peer has sent for a request.
    ///
    /// Those that nobody can answer any more do not come.
    pub fn poll_request_update(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        loop {
            let event = self.output.poll_request_update(request_id)?;
            if let Event::Control { request_id, .. } = event.message
                && self.requests.updated_by(request_id).is_some()
            {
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
            self.note_polled(Some(&event));
        }
        self.receive
            .discard_data(&self.context, &mut self.output, request_id);
    }

    /// [`Event::Closed`] as soon as the session has ended, also if something else still waits.
    pub fn closed(&self) -> Option<Event> {
        self.output.closed()
    }

    /// What the peer has sent in its SETUP. `None`: it has not arrived.
    pub fn peer_setup(&self) -> Option<&Setup> {
        self.control.peer_setup()
    }

    /// Returns `true` if there is something for the transport, so that `poll_write` has to be
    /// called.
    pub fn has_actions(&self) -> bool {
        self.output.has_actions() || self.send.may_open()
    }

    /// From now on, the application knows.
    pub(super) fn note_polled(&mut self, event: Option<&Timed<Event>>) {
        if let Some(Event::DeliveryCancelled {
            request_id,
            data_stream_id,
            ..
        }) = event.map(|event| &event.message)
        {
            self.send.on_cancel_polled((*request_id, *data_stream_id));
        }
    }
}
