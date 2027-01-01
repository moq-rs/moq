//! `MoQRelay` with tasks: each session has one, and there is one more for the timeouts. Timers and
//! tasks come from the [`Runtime`] alone, so this works with every runtime that `moqt` knows.

use std::collections::HashMap;
use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Instant;

use event_listener::Event as Signal;
use moqr::{MoQRelay, RelayAction, RelaySettings, SessionId, SessionMessage};
use moqt::proto::{Command, ControlMessage, Event, Goaway, RequestError, Timed};
use moqt::{Error, MoQTSession, Runtime, SessionOutput, mode};
use sansio::Protocol;

/// What a session may say before it is somebody else's turn.
const MAX_OUTPUTS: usize = 64;

/// Its clones are the same relay.
#[derive(Debug, Clone)]
pub struct Relay(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    runtime: Arc<dyn Runtime>,
    authorize: Authorize,
    inner: Mutex<Inner>,
    /// The next timeout is earlier now, or there is none any more.
    changed: Arc<Signal>,
}

type Check =
    dyn Fn(&MoQTSession<mode::Relay>, &ControlMessage) -> Result<(), RequestError> + Send + Sync;

/// What a peer may do.
struct Authorize(Box<Check>);

impl fmt::Debug for Authorize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Authorize")
    }
}

#[derive(Debug)]
struct Inner {
    relay: MoQRelay,
    sessions: HashMap<SessionId, Arc<MoQTSession<mode::Relay>>>,
    /// When the task for the timeouts looks again.
    wakes_at: Option<Instant>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.changed.notify(1);
    }
}

/// However the task of a session ends, the relay forgets the session.
struct Guest<'a>(&'a Shared, SessionId);

impl Drop for Guest<'_> {
    fn drop(&mut self) {
        let Self(shared, id) = self;
        shared.with(|inner, _| {
            inner.sessions.remove(id);
            inner.relay.remove_session(*id);
        });
    }
}

impl Relay {
    /// Everybody may do everything that the settings allow.
    pub fn new(runtime: Arc<dyn Runtime>, settings: RelaySettings) -> Self {
        Self::with_authorization(runtime, settings, |_, _| Ok(()))
    }

    /// `authorize` decides about each request of a peer, before the relay knows of it. The peer
    /// gets the error.
    ///
    /// It sees the request with its tokens, and the session with the SETUP of the peer. It also
    /// gets every REQUEST_UPDATE, which ends its request if it is refused. All tasks of the relay
    /// call it, so it must not block.
    pub fn with_authorization(
        runtime: Arc<dyn Runtime>,
        settings: RelaySettings,
        authorize: impl Fn(&MoQTSession<mode::Relay>, &ControlMessage) -> Result<(), RequestError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let inner = Inner {
            relay: MoQRelay::new(runtime.now(), settings),
            sessions: HashMap::new(),
            wakes_at: None,
        };
        let changed = Arc::new(Signal::new());
        let shared = Arc::new(Shared {
            runtime: runtime.clone(),
            authorize: Authorize(Box::new(authorize)),
            inner: Mutex::new(inner),
            changed: changed.clone(),
        });
        let timeouts = run_timeouts(runtime.clone(), Arc::downgrade(&shared), changed);
        runtime.spawn(Box::pin(timeouts));
        Self(shared)
    }

    /// Until the session ends. Each session needs a task of its own.
    pub async fn run(&self, session: MoQTSession<mode::Relay>) -> Result<(), Error> {
        let session = Arc::new(session);
        let id = self.0.with(|inner, _| {
            let id = inner.relay.add_session();
            inner.sessions.insert(id, session.clone());
            id
        });
        let _guest = Guest(&self.0, id);
        while let Some(output) = session.next().await? {
            let more = std::iter::from_fn(|| session.try_next());
            let outputs = std::iter::once(output).chain(more).take(MAX_OUTPUTS);
            let outputs = outputs.filter(|output| self.0.is_allowed(&session, output));
            // `authorize` runs here, without the lock.
            let outputs: Vec<_> = outputs.collect();
            self.0.with(|inner, now| {
                for output in outputs {
                    inner.handle_output(now, id, output);
                }
            });
            yield_now().await;
        }
        Ok(())
    }

    /// Tells everybody to leave. Their sessions go on until they do, or until the timeout.
    pub fn goaway(&self, goaway: &Goaway) {
        self.0.with(|inner, _| inner.relay.goaway(goaway));
    }

    /// Closes all sessions.
    pub async fn close(&self) {
        let sessions: Vec<_> = self.0.lock().sessions.values().cloned().collect();
        for session in sessions {
            session.close().await;
        }
    }

    /// To look at it.
    #[allow(dead_code)] // Only tests do.
    pub fn with<T>(&self, action: impl FnOnce(&MoQRelay) -> T) -> T {
        action(&self.0.lock().relay)
    }
}

impl Shared {
    /// The relay comes first, and then the session: never the other way round.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers a request that is not allowed. The relay never hears of it: if the peer cancels it
    /// later, it is a request that the relay does not know.
    fn is_allowed(&self, session: &MoQTSession<mode::Relay>, output: &SessionOutput) -> bool {
        let SessionOutput::Event(Event::Control {
            request_id,
            message,
        }) = output
        else {
            return true;
        };
        if !message.is_request() {
            return true;
        }
        let Err(error) = (self.authorize.0)(session, message) else {
            return true;
        };
        let refusal = Command::Control {
            request_id: *request_id,
            message: error.into(),
        };
        if let Err(error) = session.handle_event(refusal) {
            // The request or the session has ended already.
            log::debug!("{request_id:?}: {error}");
        }
        false
    }

    /// Whatever happens here, the sessions learn of it at once.
    fn with<T>(&self, action: impl FnOnce(&mut Inner, Instant) -> T) -> T {
        let mut inner = self.lock();
        let now = self.runtime.now();
        let result = action(&mut inner, now);
        inner.flush(now);
        let next = inner.relay.poll_timeout();
        if next.is_some_and(|next| inner.wakes_at.is_none_or(|at| next < at)) {
            inner.wakes_at = next;
            self.changed.notify(1);
        }
        result
    }
}

impl Inner {
    fn handle_output(&mut self, now: Instant, id: SessionId, output: SessionOutput) {
        let result = match output {
            SessionOutput::Event(event) => {
                let event = SessionMessage::new(id, event);
                self.relay.handle_event(Timed::new(now, event))
            }
            SessionOutput::Data(data) => {
                let data = SessionMessage::new(id, data);
                self.relay.handle_read(Timed::new(now, data))
            }
            SessionOutput::HasRoom => {
                self.relay.session_ready(id);
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            log::error!("{id:?}: {error}");
        }
    }

    fn flush(&mut self, now: Instant) {
        let Self {
            relay, sessions, ..
        } = self;
        relay.flush(now, |id, action| {
            let Some(session) = sessions.get(&id) else {
                return Err(moqt::proto::Error::Closed);
            };
            match action.message {
                RelayAction::Command(command) => session.handle_event(command),
                RelayAction::Data(data) => session.handle_write(data),
                _ => Ok(()),
            }
        });
    }
}

/// Until the last `Relay` is gone.
async fn run_timeouts(runtime: Arc<dyn Runtime>, relay: Weak<Shared>, changed: Arc<Signal>) {
    let mut timer = runtime.new_timer(runtime.now());
    loop {
        // Before the look at the relay, so that no change in between is lost.
        let mut notified = changed.listen();
        let Some(shared) = relay.upgrade() else {
            return;
        };
        let next = shared.with(|inner, now| {
            if let Err(error) = inner.relay.handle_timeout(now) {
                log::error!("{error}");
            }
            inner.flush(now);
            inner.wakes_at = inner.relay.poll_timeout();
            inner.wakes_at
        });
        drop(shared);
        if let Some(next) = next {
            timer.as_mut().reset(next);
        }
        poll_fn(|cx| {
            if Pin::new(&mut notified).poll(cx).is_ready() {
                return Poll::Ready(());
            }
            match next {
                Some(_) => timer.as_mut().poll(cx),
                None => Poll::Pending,
            }
        })
        .await;
    }
}

/// A peer that never stops cannot keep the others from this thread.
async fn yield_now() {
    let mut has_yielded = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut has_yielded, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}
