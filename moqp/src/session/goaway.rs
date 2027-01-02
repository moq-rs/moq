//! GOAWAY for the whole session or for one request (9.2), and draining.

use super::bidi_stream_control::Track;
use super::receive_streams::FetchData;
use super::{MoQSession, Role, api_error};
use crate::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use crate::compat18::goaway_request_id;
use crate::framer::{Frame, StreamContext};
use crate::message::{ControlMessage, Goaway};
use crate::timers::TimerId;
use crate::{Error, Event, RequestId};

impl MoQSession {
    pub(super) fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        if self.control.has_sent_goaway() {
            return Err(api_error("a second GOAWAY is not allowed"));
        }
        if self.context.role() == Role::Client && !goaway.new_session_uri.is_empty() {
            return Err(api_error("a client cannot send the server to another URI"));
        }
        let timeout = goaway.timeout.filter(|timeout| !timeout.is_zero());
        let request_id = goaway_request_id(self.context.version(), self.requests.next_peer_id());
        let frame = Frame::Goaway { goaway, request_id };
        let message = self.encode(StreamContext::None, frame)?;
        self.control
            .send_goaway(&self.context, &mut self.output, message);
        if let Some(timeout) = timeout {
            self.arm(TimerId::Goaway(None), timeout);
        }
        self.drain();
        Ok(())
    }

    pub(super) fn on_goaway(&mut self, goaway: Goaway, request_id: Option<u64>) {
        if self.control.has_received_goaway() {
            return self.violation("a second GOAWAY on the control stream");
        }
        if self.context.role() == Role::Server && !goaway.new_session_uri.is_empty() {
            return self.violation("a client sent a GOAWAY with a URI");
        }
        // It tells us which of our requests are too late.
        if request_id.is_some_and(|id| id % 2 != self.context.role().first_request_id()) {
            return self.close_with(
                SessionCloseErrorCode::INVALID_REQUEST_ID,
                "the Request ID in GOAWAY is not one of ours",
            );
        }
        self.control.on_goaway();
        self.emit(Event::Goaway(goaway));
    }

    pub(super) fn on_goaway_timeout(&mut self) {
        if self.has_open_requests() {
            self.close_with(
                SessionCloseErrorCode::GOAWAY_TIMEOUT,
                "requests were still open after the GOAWAY timeout",
            );
        } else {
            self.close_with(SessionCloseErrorCode::NO_ERROR, "");
        }
    }

    // --- For one request

    /// The peer should make the request again, somewhere else, and end this one.
    pub(super) fn request_goaway(
        &mut self,
        request_id: RequestId,
        goaway: Goaway,
    ) -> Result<(), Error> {
        let request = self.requests.get(request_id).ok_or(Error::UnknownId)?;
        if request.goaway_sent {
            return Err(api_error("a second GOAWAY is not allowed"));
        }
        if request.stream.has_send_ended() || request.is_publisher() && request.is_ending() {
            return Err(api_error("the request is ending already"));
        }
        if !request.is_ours && !request.accepted {
            return Err(api_error("the request needs an answer first"));
        }
        if self.context.role() == Role::Client && !goaway.new_session_uri.is_empty() {
            return Err(api_error("a client cannot send the server to another URI"));
        }
        let timeout = goaway.timeout.filter(|timeout| !timeout.is_zero());
        let frame = Frame::Goaway {
            goaway,
            request_id: None,
        };
        let message = self.encode_on_request(request_id, frame)?;
        self.queue_on_request(request_id, message, false);
        if let Some(request) = self.requests.get_mut(request_id) {
            request.goaway_sent = true;
        }
        if let Some(timeout) = timeout {
            self.arm(TimerId::Goaway(Some(request_id)), timeout);
        }
        Ok(())
    }

    /// A hint. If the peer means it, it resets the stream later.
    pub(super) fn on_request_goaway(&mut self, request_id: RequestId, goaway: Goaway) {
        let is_from_client = self.context.role() == Role::Server;
        let Some(request) = self.requests.get_mut(request_id) else {
            return;
        };
        if std::mem::replace(&mut request.goaway_received, true) {
            return self.violation("a second GOAWAY on a request stream");
        }
        if is_from_client && !goaway.new_session_uri.is_empty() {
            return self.violation("a client sent a GOAWAY with a URI");
        }
        // The application has seen or said the last of it, but the session has not.
        let has_ended = match &request.track {
            Track::Publisher(_) => request.is_ending(),
            Track::Fetch(_) => {
                request.accepted && self.receive.fetch(request_id) == Some(FetchData::Ended)
            }
            Track::Subscriber(_) | Track::Status | Track::Namespaces(_) => false,
        };
        // The application does not know a FETCH that stands in for a fill.
        if !has_ended && self.requests.fill_of(request_id).is_none() {
            self.emit(Event::Control {
                request_id,
                message: ControlMessage::Goaway(goaway),
            });
        }
    }

    pub(super) fn on_request_goaway_timeout(&mut self, request_id: RequestId) {
        let reason = "the request was still open after the GOAWAY timeout";
        self.on_request_failed(request_id, ResetStreamErrorCode::GOING_AWAY, reason);
    }

    // --- Draining

    pub(super) fn drain(&mut self) {
        self.control.drain();
        // They get an answer now.
        self.admit_requests();
        self.check_for_close_on_drain();
    }

    /// Closing throws away what has not arrived yet, so the last answers get
    /// some time. A GOAWAY always gets all of it: its stream does not end, so
    /// nobody tells us when it has arrived.
    pub(super) fn check_for_close_on_drain(&mut self) {
        if !self.control.is_draining() || self.output.is_closed() || self.has_open_requests() {
            return;
        }
        if self.control.has_sent_goaway() || !self.send.is_idle() {
            if !self.output.is_armed(TimerId::DrainFlush) {
                self.arm(
                    TimerId::DrainFlush,
                    self.context.settings().drain_flush_timeout,
                );
            }
        } else {
            self.close_with(SessionCloseErrorCode::NO_ERROR, "");
        }
    }
}
