//! What the handles of an application and the driver share.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Instant;

use moqp::{Command, Setup, Timed, TransportAction, TransportInput, Version};
use sansio::Protocol;

use super::core_session::CoreSession;
use super::handles::Handles;
use super::raw::Raw;
use super::wakes::Signals;
use crate::{Error, TransportError};
use crate::{MoQUri, Runtime};

/// The session of the core, and who waits for what.
pub(crate) struct MoQTSessionRef {
    pub(crate) runtime: Arc<dyn Runtime>,
    pub(super) signals: Signals,
    /// Never locked during a system call or an `await`, or while a task is woken.
    state: Mutex<SessionState>,
}

/// Every handle prints this, and the state is long.
impl fmt::Debug for MoQTSessionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MoQTSessionRef").finish_non_exhaustive()
    }
}

impl MoQTSessionRef {
    pub(crate) fn new(runtime: Arc<dyn Runtime>, front: FrontEnd) -> Self {
        let state = Mutex::new(SessionState::new(runtime.now(), front));
        Self {
            runtime,
            signals: Signals::default(),
            state,
        }
    }

    /// Do not wait in `action`, and do not drop a handle there: that locks it again.
    pub(crate) fn with<T>(&self, action: impl FnOnce(&mut SessionState) -> T) -> T {
        let now = self.runtime.now();
        // Only a panic of the application can poison it: one in `MoQTSession::with`. That
        // must not take the connection down.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.core.set_now(now);
        let result = action(&mut state);
        let wakes = std::mem::take(state.core.wakes());
        drop(state);
        wakes.run(&self.signals);
        result
    }

    /// For the handles of an application.
    pub(crate) fn handles<T>(&self, action: impl FnOnce(&mut Handles, &mut CoreSession) -> T) -> T {
        self.with(|state| {
            let (handles, core) = state.handles();
            action(handles, core)
        })
    }

    /// For a relay.
    pub(super) fn raw<T>(&self, action: impl FnOnce(&mut Raw, &mut CoreSession) -> T) -> T {
        self.with(|state| {
            let (raw, core) = state.raw();
            action(raw, core)
        })
    }

    /// Whether somebody has the lock in this moment.
    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        matches!(
            self.state.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Rechecks the session state whenever the signal fires.
    pub(super) async fn wait<T>(
        &self,
        signal: &event_listener::Event,
        mut look: impl FnMut(&mut SessionState) -> Poll<T>,
    ) -> T {
        loop {
            // Listen before checking state so a change before the await cannot be missed.
            event_listener::listener!(signal => notified);
            if let Poll::Ready(result) = self.with(&mut look) {
                return result;
            }
            notified.await;
        }
    }
}

/// Every handle of the application has one. When the last one goes, the session ends.
#[derive(Debug)]
pub(crate) struct Handle(Arc<MoQTSessionRef>);

impl Handle {
    pub(crate) fn new(inner: Arc<MoQTSessionRef>) -> Self {
        inner.with(|state| state.handles += 1);
        Self(inner)
    }
}

impl std::ops::Deref for Handle {
    type Target = MoQTSessionRef;

    fn deref(&self) -> &MoQTSessionRef {
        &self.0
    }
}

impl Clone for Handle {
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.with(|state| {
            state.handles -= 1;
            if state.handles == 0 {
                state.abandon();
            }
        });
    }
}

/// Passes on what one part has to say to the other.
#[derive(Debug)]
pub(crate) struct SessionState {
    core: CoreSession,
    /// It stays the same one.
    front: FrontEnd,
    /// How many `Handle`s there are.
    handles: usize,
}

/// How the application uses the session, by its mode.
#[derive(Debug)]
pub(crate) enum FrontEnd {
    Handles(Box<Handles>),
    Raw(Raw),
}

impl FrontEnd {
    /// `max_items`: see `Config::subscription_receive`.
    pub(crate) fn handles(max_items: usize) -> Self {
        Self::Handles(Box::new(Handles::new(max_items)))
    }

    pub(crate) fn raw() -> Self {
        Self::Raw(Raw::default())
    }

    fn sort(&mut self, core: &mut CoreSession) {
        match self {
            Self::Handles(handles) => handles.sort(core),
            Self::Raw(raw) => raw.sort(core),
        }
    }

    fn on_room(&mut self, core: &mut CoreSession) {
        match self {
            Self::Handles(handles) => handles.on_room(core.wakes()),
            Self::Raw(raw) => raw.on_room(core.wakes()),
        }
    }

    fn finish(&mut self, core: &mut CoreSession) {
        match self {
            Self::Handles(handles) => handles.finish(core.wakes()),
            Self::Raw(raw) => raw.finish(core.wakes()),
        }
    }
}

impl SessionState {
    fn new(now: Instant, front: FrontEnd) -> Self {
        Self {
            core: CoreSession::new(now),
            front,
            handles: 0,
        }
    }

    // --- For the application

    pub(super) fn handles(&mut self) -> (&mut Handles, &mut CoreSession) {
        match &mut self.front {
            FrontEnd::Handles(handles) => (handles, &mut self.core),
            FrontEnd::Raw(_) => unreachable!("the type of the session excludes this"),
        }
    }

    pub(super) fn raw(&mut self) -> (&mut Raw, &mut CoreSession) {
        match &mut self.front {
            FrontEnd::Raw(raw) => (raw, &mut self.core),
            FrontEnd::Handles(_) => unreachable!("the type of the session excludes this"),
        }
    }

    /// Every call goes through here, so that nothing stays in the core that somebody
    /// waits for.
    pub(super) fn call<T>(
        &mut self,
        action: impl FnOnce(&mut moqp::MoQSession, Instant) -> Result<T, moqp::Error>,
    ) -> Result<T, Error> {
        let result = self.core.call(action);
        self.front.sort(&mut self.core);
        result
    }

    pub(super) fn command(&mut self, command: Command) -> Result<(), Error> {
        let result = self.core.command(command);
        self.front.sort(&mut self.core);
        result
    }

    /// One that can fetch requests. Of a relay, there is only one, and its `Handle` follows.
    pub(super) fn drop_session(&mut self) {
        if let FrontEnd::Handles(handles) = &mut self.front {
            handles.drop_session(&mut self.core);
        }
    }

    /// The application has dropped everything. What was written still goes out.
    fn abandon(&mut self) {
        // First, so that no request comes after those that are there.
        let _ = self.core.command(Command::Drain);
        if let FrontEnd::Raw(raw) = &mut self.front {
            raw.abandon(&mut self.core);
        }
        self.front.sort(&mut self.core);
        self.core.wake_driver();
    }

    /// See `Signals::phase_changed`.
    pub(crate) fn poll_begun(&self) -> Poll<Result<(Arc<Setup>, Version), Error>> {
        self.core.poll_begun()
    }

    /// Ready when the session is over and the peer has been told.
    pub(super) fn poll_over(&self) -> Poll<Result<(), Error>> {
        self.core.poll_over()
    }

    // --- For the driver

    pub(crate) fn now(&self) -> Instant {
        self.core.now()
    }

    /// The handshake is through.
    pub(crate) fn begin(&mut self, session: moqp::MoQSession, uri: Option<MoQUri>) {
        self.core.begin(session, uri);
        if self.is_abandoned() {
            let _ = self.command(Command::Drain);
        }
    }

    /// The application has dropped everything.
    pub(crate) fn is_abandoned(&self) -> bool {
        self.handles == 0
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.core.end().is_some()
    }

    /// Without a word of the core.
    pub(crate) fn finish(&mut self, end: Error) {
        if self.core.finish(end) {
            self.front.finish(&mut self.core);
        }
    }

    /// `error`: why the connection was lost, if this says so.
    pub(crate) fn handle_input(
        &mut self,
        input: Timed<TransportInput>,
        error: Option<TransportError>,
    ) {
        self.core.handle_input(input, error);
        self.front.sort(&mut self.core);
        self.front.on_room(&mut self.core);
    }

    pub(crate) fn poll_timeout(&mut self) -> Option<Instant> {
        self.core.poll_timeout()
    }

    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        self.core.handle_timeout(now);
        self.front.sort(&mut self.core);
        self.front.on_room(&mut self.core);
    }

    /// At once, whatever is still open.
    pub(crate) fn close(&mut self) {
        let _ = self.call(|core, now| core.close(now));
    }

    pub(crate) fn take_actions(&mut self) -> Vec<Timed<TransportAction>> {
        self.core.take_actions()
    }

    /// Wakes it when a handle has done something.
    pub(crate) fn set_driver(&mut self, cx: &Context<'_>) {
        self.core.set_driver(cx);
    }

    /// The driver has nothing more to do.
    pub(crate) fn set_told(&mut self) {
        if self.core.set_told() {
            self.front.finish(&mut self.core);
        }
    }
}
