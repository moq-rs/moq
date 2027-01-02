//! The session of the core, from its begin to its end, whoever uses it.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use moqp::code::SessionCloseErrorCode;
use moqp::message::{ControlMessage, Goaway, Setup};
use moqp::object::TrackItem;
use moqp::transport::{TransportAction, TransportInput};
use moqp::{Command, Event, MoQPublishError, Ready, RequestId, Timed, TrackData, Version};
use sansio::Protocol;

use super::wakes::Wakes;
use crate::MoQUri;
use crate::{Error, TransportError};

#[derive(Debug)]
pub(crate) struct CoreSession {
    now: Instant,
    /// `None`: the handshake is not through. It stays after its end, for what nobody has read.
    session: Option<moqp::MoQSession>,
    /// From the peer. Then the session has begun.
    setup: Option<Arc<Setup>>,
    /// That a client wants, if the transport knows it.
    uri: Option<MoQUri>,
    /// Why the connection was lost.
    lost: Option<TransportError>,
    /// Set once. Everybody who waits, or comes later, gets it.
    end: Option<Error>,
    /// The peer has been told, or cannot be.
    is_told: bool,
    /// Set when it sleeps.
    driver: Option<Waker>,
    wakes: Wakes,
}

impl CoreSession {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            now,
            session: None,
            setup: None,
            uri: None,
            lost: None,
            end: None,
            is_told: false,
            driver: None,
            wakes: Wakes::default(),
        }
    }

    pub(super) fn now(&self) -> Instant {
        self.now
    }

    /// The time does not go back.
    pub(super) fn set_now(&mut self, now: Instant) {
        self.now = self.now.max(now);
    }

    pub(super) fn wakes(&mut self) -> &mut Wakes {
        &mut self.wakes
    }

    pub(super) fn wake_driver(&mut self) {
        self.wakes.wake(&mut self.driver);
    }

    // --- To the core

    /// After this, somebody has to look at what comes out.
    pub(super) fn call<T>(
        &mut self,
        action: impl FnOnce(&mut moqp::MoQSession, Instant) -> Result<T, moqp::Error>,
    ) -> Result<T, Error> {
        if let Some(end) = &self.end {
            return Err(end.clone());
        }
        let Some(session) = &mut self.session else {
            let error = MoQPublishError::ApiError("the session has not begun");
            return Err(Error::Api(error.into()));
        };
        let result = action(session, self.now);
        self.wake_driver();
        result.map_err(Error::Api)
    }

    pub(super) fn command(&mut self, command: Command) -> Result<(), Error> {
        self.call(|session, now| session.handle_event(Timed::new(now, command)))
    }

    pub(super) fn write(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let data = TrackData::new(request_id, item);
        self.call(|session, now| session.handle_write(Timed::new(now, data)))
    }

    /// While somebody looks at what comes out. An error means that there is nothing to do.
    pub(super) fn command_quietly(&mut self, command: Command) {
        if let Err(error) = self.command(command) {
            log::trace!("{error}");
        }
    }

    // --- From the core

    /// What is about the session itself, which nobody has to take out of the core. Returns whether
    /// it has just ended.
    pub(super) fn look(&mut self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        if self.setup.is_none()
            && let Some(setup) = session.peer_setup()
        {
            let setup = setup.clone();
            self.on_setup(setup);
        }
        let closed = self.session.as_ref().and_then(moqp::MoQSession::closed);
        if let Some(Event::Closed { code, by_peer }) = closed {
            let closed = Error::Closed { code, by_peer };
            return self.finish(self.lost.clone().map_or(closed, Error::Transport));
        }
        false
    }

    /// Takes something out of the core, which may let more input through then.
    pub(super) fn take<T>(
        &mut self,
        poll: impl FnOnce(&mut moqp::MoQSession) -> Option<Timed<T>>,
    ) -> Option<T> {
        let session = self.session.as_mut()?;
        let (had_actions, timeout) = (session.has_actions(), session.poll_timeout());
        let output = poll(session)?.message;
        // If there were some, the driver knows.
        let has_work = !had_actions && session.has_actions();
        if has_work || session.poll_timeout() != timeout {
            self.wake_driver();
        }
        Some(output)
    }

    /// What has something to take now, for somebody who takes the output by request.
    pub(super) fn poll_ready(&mut self) -> Option<Ready> {
        self.session.as_mut()?.poll_ready()
    }

    /// Nobody is left for this request.
    pub(super) fn discard(&mut self, request_id: RequestId) {
        if let Some(session) = &mut self.session {
            session.discard(request_id);
            self.wake_driver();
        }
    }

    pub(super) fn has_output(&self) -> bool {
        self.session.as_ref().is_some_and(|it| it.has_output())
    }

    /// See `MoQSession::can_begin_stream`.
    pub(super) fn can_begin_stream(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|it| it.can_begin_stream())
    }

    fn on_setup(&mut self, mut setup: Setup) {
        // The core has refused them in SETUP if the transport has them.
        if let Some(uri) = &self.uri {
            setup.path = Some(uri.path().to_owned());
            setup.authority = Some(uri.authority().to_owned());
        }
        self.setup = Some(Arc::new(setup));
        self.wakes.phase_changed();
    }

    // --- The begin and the end

    /// The handshake is through.
    pub(super) fn begin(&mut self, session: moqp::MoQSession, uri: Option<MoQUri>) {
        self.session = Some(session);
        self.uri = uri;
    }

    /// See `Signals::phase_changed`.
    pub(super) fn poll_begun(&self) -> Poll<Result<(Arc<Setup>, Version), Error>> {
        if let Some(end) = &self.end {
            return Poll::Ready(Err(end.clone()));
        }
        if let (Some(setup), Some(session)) = (&self.setup, &self.session) {
            return Poll::Ready(Ok((setup.clone(), session.version())));
        }
        Poll::Pending
    }

    pub(super) fn end(&self) -> Option<&Error> {
        self.end.as_ref()
    }

    /// For those who wait for one thing after the other: `None` if the session has ended
    /// in good order.
    pub(super) fn poll_no_more<T>(&self) -> Poll<Result<Option<T>, Error>> {
        match &self.end {
            None => Poll::Pending,
            Some(end) if end.is_no_error() => Poll::Ready(Ok(None)),
            Some(end) => Poll::Ready(Err(end.clone())),
        }
    }

    /// Ready when the session is over and the peer has been told.
    pub(super) fn poll_over(&self) -> Poll<Result<(), Error>> {
        match &self.end {
            Some(end) if self.is_told => Poll::Ready(if end.is_no_error() {
                Ok(())
            } else {
                Err(end.clone())
            }),
            _ => Poll::Pending,
        }
    }

    /// The first reason counts. Returns whether this is it: then whoever waits has to hear it.
    pub(super) fn finish(&mut self, end: Error) -> bool {
        if self.end.is_some() {
            return false;
        }
        log::debug!("the session has ended: {end}");
        self.end = Some(end);
        self.wakes.phase_changed();
        true
    }

    /// The driver has nothing more to do.
    pub(super) fn set_told(&mut self) -> bool {
        let is_new = self.finish(Error::Closed {
            code: SessionCloseErrorCode::INTERNAL_ERROR,
            by_peer: false,
        });
        self.is_told = true;
        self.wakes.phase_changed();
        // Without the driver, nothing more comes. An error: it has ended before.
        if let Some(session) = &mut self.session {
            let _ = session.close(self.now);
        }
        is_new
    }

    // --- For the driver

    /// `error`: why the connection was lost, if this says so.
    pub(super) fn handle_input(
        &mut self,
        input: Timed<TransportInput>,
        error: Option<TransportError>,
    ) {
        self.lost = self.lost.take().or(error);
        if let Some(session) = &mut self.session
            && let Err(error) = session.handle_read(input)
        {
            log::error!("the session refused an input: {error}");
        }
    }

    pub(super) fn poll_timeout(&mut self) -> Option<Instant> {
        self.session.as_mut()?.poll_timeout()
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) {
        self.set_now(now);
        if let Some(session) = &mut self.session
            && let Err(error) = session.handle_timeout(self.now)
        {
            log::error!("the session refused a timeout: {error}");
        }
    }

    pub(super) fn take_actions(&mut self) -> Vec<Timed<TransportAction>> {
        let session = self.session.as_mut();
        let actions = session.map(|it| std::iter::from_fn(|| it.poll_write()).collect());
        actions.unwrap_or_default()
    }

    /// Wakes it when somebody has done something.
    pub(super) fn set_driver(&mut self, cx: &Context<'_>) {
        self.wakes.park(&mut self.driver, cx);
    }
}

/// For one request.
pub(super) fn goaway(request_id: RequestId, goaway: Goaway) -> Command {
    Command::Control {
        request_id,
        message: ControlMessage::Goaway(goaway),
    }
}

pub(super) fn is_too_far_behind(error: &Error) -> bool {
    let too_far_behind = MoQPublishError::TooFarBehind;
    matches!(error, Error::Api(moqp::Error::MoQPublishError(error)) if *error == too_far_behind)
}
