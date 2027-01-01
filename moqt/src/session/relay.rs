//! The methods of a session in the mode `Relay`, which has everything in one place.

use moqp::{Command, Event, TrackData};

use super::MoQTSession;
use crate::Error;
use crate::mode::Relay;

/// What comes out of a session in the mode [`Relay`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SessionOutput {
    /// An event, but never [`Event::Closed`]: [`MoQTSession::next`] has other ways to say that.
    Event(Event),
    /// A piece of a track.
    Data(TrackData),
    /// There is room again, after [`MoQTSession::handle_write`] has refused to begin a stream. This
    /// comes once, however many were refused. If there is not enough room for all of them, the next
    /// refusal brings it again.
    HasRoom,
}

/// A session where everything comes out of one place.
impl MoQTSession<Relay> {
    /// Waits for what comes next. Returns `None` when the session has ended without an error.
    ///
    /// Only one task may call this and [`try_next`](Self::try_next): with two of them, each gets
    /// only a part, and nobody knows the order any more. The others can use the same session in an
    /// [`Arc`](std::sync::Arc) for commands and data.
    ///
    /// If the future is dropped, nothing is lost.
    pub async fn next(&self) -> Result<Option<SessionOutput>, Error> {
        let event_received = &self.handle.signals.event_received;
        self.handle
            .wait(event_received, |state| {
                let (raw, core) = state.raw();
                raw.poll_output(core)
            })
            .await
    }

    /// Returns what comes next if it is there already.
    pub fn try_next(&self) -> Option<SessionOutput> {
        self.handle.raw(|raw, core| raw.take_output(core))
    }

    /// Takes requests, answers and the rest of the control plane.
    ///
    /// The IDs of new requests are up to the caller: each is
    /// [`RequestId::Local`](moqp::RequestId::Local) with a number that this session has not had.
    ///
    /// # Errors
    ///
    /// [`Closed`](moqp::Error::Closed) if the session has ended. [`next`](Self::next) says why.
    pub fn handle_event(&self, command: Command) -> Result<(), moqp::Error> {
        let result = self.handle.with(|state| state.command(command));
        result.map_err(to_core_error)
    }

    /// Takes objects.
    ///
    /// # Errors
    ///
    /// [`TooFarBehind`](moqp::MoQPublishError::TooFarBehind) if there is no room. The item has to
    /// come again then: when the stream is unblocked, as [`Event::FlowControl`] says, or after
    /// [`SessionOutput::HasRoom`] if it was to begin a stream.
    pub fn handle_write(&self, data: TrackData) -> Result<(), moqp::Error> {
        let TrackData {
            request_id, item, ..
        } = data;
        let result = self
            .handle
            .raw(|raw, core| raw.write(core, request_id, item));
        result.map_err(to_core_error)
    }
}

/// Why the session has ended, `next` tells.
fn to_core_error(error: Error) -> moqp::Error {
    match error {
        Error::Api(error) => error,
        _ => moqp::Error::Closed,
    }
}
