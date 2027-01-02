//! The task of a session: it carries everything between the core and the connection.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use moqp::code::SessionCloseErrorCode;
use moqp::transport::{TransportAction, TransportInput};
use moqp::{Role, Timed};

use crate::session::Config;
use crate::session::state::{MoQTSessionRef, SessionState};
use crate::transport::{Connected, Connection};
use crate::{AsyncTimer, Error};

/// So many inputs of the connection come before the timer has its turn.
///
/// Each of them can have to wait until `quinn` has sent its packets, so few of them already take
/// milliseconds under load. The benchmark of the relay shows that.
pub(crate) const INPUTS: usize = 16;

/// After so many rounds without a pause, other tasks get their turn. With two, one input does not
/// wake the task again, because the second round finds nothing.
pub(crate) const ROUNDS: usize = 2;

/// When the application has dropped all handles, the rest of its data has this much time.
const LINGER: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct MoQDriver {
    inner: Arc<MoQTSessionRef>,
    connection: Box<dyn Connection>,
    /// Made when it is needed first.
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    /// What the timer is set to.
    timer_deadline: Option<Instant>,
    /// When the session closes, whatever is open.
    linger: Option<Instant>,
    phase: Phase,
}

#[derive(Debug)]
enum Phase {
    Connecting(Box<(Role, Config)>),
    Running,
    /// The session has ended, but the peer does not know yet.
    Closing,
    Over,
}

enum Round {
    GoesOn,
    /// Something will wake the task.
    Waits,
}

impl MoQDriver {
    pub(crate) fn new(
        inner: Arc<MoQTSessionRef>,
        connection: Box<dyn Connection>,
        role: Role,
        config: Config,
    ) -> Self {
        Self {
            inner,
            connection,
            timer: None,
            timer_deadline: None,
            linger: None,
            phase: Phase::Connecting(Box::new((role, config))),
        }
    }
}

impl Future for MoQDriver {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        for _ in 0..ROUNDS {
            let round = match this.phase {
                Phase::Connecting(_) => this.connect(cx),
                Phase::Running => this.round(cx),
                Phase::Closing => match this.connection.poll_closed(cx) {
                    Poll::Ready(()) => {
                        this.phase = Phase::Over;
                        this.inner.with(|state| state.set_told());
                        return Poll::Ready(());
                    }
                    Poll::Pending => Round::Waits,
                },
                Phase::Over => return Poll::Ready(()),
            };
            if matches!(round, Round::Waits) {
                return Poll::Pending;
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Also if the runtime has thrown the task away: nobody may wait for it then.
impl Drop for MoQDriver {
    fn drop(&mut self) {
        self.inner.with(|state| state.set_told());
    }
}

impl MoQDriver {
    // --- The handshake

    fn connect(&mut self, cx: &mut Context<'_>) -> Round {
        let is_abandoned = self.inner.with(|state| {
            state.set_driver(cx);
            state.is_abandoned()
        });
        if is_abandoned {
            self.give_up(SessionCloseErrorCode::NO_ERROR, String::new());
            return Round::GoesOn;
        }
        match self.connection.poll_connected(cx) {
            Poll::Pending => return Round::Waits,
            Poll::Ready(Ok(connected)) => self.begin(connected),
            Poll::Ready(Err(error)) => {
                self.inner.with(|state| state.finish(error.into()));
                self.phase = Phase::Closing;
            }
        }
        Round::GoesOn
    }

    fn begin(&mut self, connected: Connected) {
        let Phase::Connecting(begin) = std::mem::replace(&mut self.phase, Phase::Running) else {
            return;
        };
        let (role, config) = *begin;
        let now = self.inner.runtime.now();
        let Connected {
            version,
            transport_type,
            supports_datagrams,
            uri,
        } = connected;
        let core = match version {
            _ if !supports_datagrams => Err("the peer does not support datagrams".to_owned()),
            None => Err("the peer chose no version of MOQT".to_owned()),
            Some(version) => config
                .begin(now, version, role, transport_type)
                .map_err(|error| error.to_string()),
        };
        match core {
            Ok(core) => self.inner.with(|state| state.begin(core, uri)),
            Err(reason) => {
                log::warn!("no session on this connection: {reason}");
                self.give_up(SessionCloseErrorCode::PROTOCOL_VIOLATION, reason);
            }
        }
    }

    /// Without a session.
    fn give_up(&mut self, code: SessionCloseErrorCode, reason: String) {
        let close = TransportAction::CloseSession { code, reason };
        let close = Timed::new(self.inner.runtime.now(), close);
        self.connection.handle_write(close);
        let by_peer = false;
        self.inner
            .with(|state| state.finish(Error::Closed { code, by_peer }));
        self.phase = Phase::Closing;
    }

    // --- The session

    fn carry(&mut self, actions: Vec<Timed<TransportAction>>) {
        for action in actions {
            self.connection.handle_write(action);
        }
    }

    /// Everything has its turn in each round, so nothing can keep the others waiting.
    fn round(&mut self, cx: &mut Context<'_>) -> Round {
        let mut has_worked = false;
        let actions = self.inner.with(|state| state.take_actions());
        self.carry(actions);
        for _ in 0..INPUTS {
            let Poll::Ready(input) = self.connection.poll_read(cx) else {
                break;
            };
            has_worked = true;
            let is_lost = matches!(input.message, TransportInput::SessionEnd { code: None });
            let error = is_lost.then(|| self.connection.error()).flatten();
            // The actions go out before the next input: the session may take no more of
            // a stream.
            let actions = self.inner.with(|state| {
                state.handle_input(input, error);
                state.take_actions()
            });
            self.carry(actions);
        }

        let inner = self.inner.clone();
        let (actions, has_ended) = inner.with(|state| {
            has_worked |= self.drive_timer(state, cx);
            let actions = state.take_actions();
            if !has_worked && actions.is_empty() {
                state.set_driver(cx);
            }
            (actions, state.has_ended())
        });
        has_worked |= !actions.is_empty();
        self.carry(actions);
        if has_ended {
            self.phase = Phase::Closing;
            return Round::GoesOn;
        }
        if has_worked {
            Round::GoesOn
        } else {
            Round::Waits
        }
    }

    /// Returns whether the time of something has come.
    fn drive_timer(&mut self, state: &mut SessionState, cx: &mut Context<'_>) -> bool {
        let runtime = &*self.inner.runtime;
        // The clock says what is due, not the timer: the one of `tokio` may still sleep
        // when a task has done much.
        let now = runtime.now();
        if state.is_abandoned() {
            self.linger.get_or_insert(now + LINGER);
        }
        let deadline = state.poll_timeout().into_iter().chain(self.linger).min();
        let Some(deadline) = deadline else {
            self.timer_deadline = None;
            return false;
        };
        if deadline > now {
            let timer = self
                .timer
                .get_or_insert_with(|| runtime.new_timer(deadline));
            // Nearly every packet asks for the time, but few change it.
            if self.timer_deadline != Some(deadline) {
                timer.as_mut().reset(deadline);
                self.timer_deadline = Some(deadline);
            }
            if timer.as_mut().poll(cx).is_pending() {
                return false;
            }
        }
        self.timer_deadline = None;
        // The timer may be a little early.
        let now = now.max(deadline);
        state.handle_timeout(now);
        if self.linger.is_some_and(|linger| linger <= now) {
            state.close();
        }
        true
    }
}
