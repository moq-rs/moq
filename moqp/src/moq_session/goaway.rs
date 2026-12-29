//! GOAWAY for the whole session (9.2), and draining.

use super::{MoQSession, Role, api_error};
use crate::compat18::goaway_request_id;
use crate::moq_framer::{Frame, StreamContext};
use crate::timers::TimerId;
use crate::{Error, Event, Goaway, SessionCloseErrorCode};

impl MoQSession {
    pub(super) fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        if self.goaway_sent {
            return Err(api_error("a second GOAWAY is not allowed"));
        }
        if self.role == Role::Client && !goaway.new_session_uri.is_empty() {
            return Err(api_error("a client cannot send the server to another URI"));
        }
        let timeout = goaway.timeout.filter(|timeout| !timeout.is_zero());
        let request_id = goaway_request_id(self.version, self.peer_request_ids.next());
        let frame = Frame::Goaway { goaway, request_id };
        let message = self.encode(StreamContext::None, frame)?;
        match self.control_stream {
            Some(stream_id) => self.send_message(stream_id, message, false),
            None => self.control_messages.push(message),
        }
        self.goaway_sent = true;
        if let Some(timeout) = timeout {
            self.arm(TimerId::Goaway(None), timeout);
        }
        self.drain();
        Ok(())
    }

    pub(super) fn on_goaway(&mut self, goaway: Goaway, request_id: Option<u64>) {
        if self.goaway_received {
            return self.violation("a second GOAWAY on the control stream");
        }
        if self.role == Role::Server && !goaway.new_session_uri.is_empty() {
            return self.violation("a client sent a GOAWAY with a URI");
        }
        // It tells us which of our requests are too late.
        if request_id.is_some_and(|id| id % 2 != self.role.first_request_id()) {
            return self.close_with(
                SessionCloseErrorCode::INVALID_REQUEST_ID,
                "the Request ID in GOAWAY is not one of ours",
            );
        }
        self.goaway_received = true;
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

    pub(super) fn drain(&mut self) {
        self.draining = true;
        self.check_for_close_on_drain();
    }

    /// Closing throws away what has not arrived yet, so the last answers get
    /// some time. A GOAWAY always gets all of it: its stream does not end, so
    /// nobody tells us when it has arrived.
    pub(super) fn check_for_close_on_drain(&mut self) {
        if !self.draining || self.closed || self.has_open_requests() {
            return;
        }
        if self.goaway_sent || !self.egress.is_idle() {
            if !self.timers.is_armed(TimerId::DrainFlush) {
                self.arm(TimerId::DrainFlush, self.settings.drain_flush_timeout);
            }
        } else {
            self.close_with(SessionCloseErrorCode::NO_ERROR, "");
        }
    }
}
