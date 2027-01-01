//! Whom to wake when the lock of a session is free again.

use std::task::{Context, Waker};

use event_listener::{Event as Signal, IntoNotification};

/// What any number of tasks may wait for. Everything else has one task, whose waker is in the
/// state.
#[derive(Debug, Default)]
pub(super) struct Signals {
    pub(super) request_received: Signal,
    pub(super) event_received: Signal,
    /// The session has begun, or has ended, or the peer has been told that.
    pub(super) phase_changed: Signal,
}

/// To wake a task runs code of its runtime, and so may dropping its waker, if that was the last
/// trace of the task. Such code may use the session, so both wait here until nobody has the lock.
#[derive(Debug, Default)]
pub(super) struct Wakes {
    wakers: Vec<Waker>,
    /// Only to be dropped: another waker is in their place.
    retired: Vec<Waker>,
    request_received: Whom,
    event_received: Whom,
    phase_changed: Whom,
}

/// Of those who wait for a signal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Whom {
    #[default]
    Nobody,
    /// There is something for one of them. If more is left after that, the core says so, and then it
    /// is the turn of the next one.
    One,
    All,
}

impl Wakes {
    /// Puts the waker of the task into `place`, where it waits for something.
    pub(super) fn park(&mut self, place: &mut Option<Waker>, cx: &Context<'_>) {
        if let Some(waker) = place
            && waker.will_wake(cx.waker())
        {
            return;
        }
        self.retired.extend(place.replace(cx.waker().clone()));
    }

    pub(super) fn wake(&mut self, place: &mut Option<Waker>) {
        self.wakers.extend(place.take());
    }

    /// Nobody waits there any more.
    pub(super) fn retire(&mut self, waker: Option<Waker>) {
        self.retired.extend(waker);
    }

    // --- See `Signals`

    pub(super) fn request_received(&mut self) {
        self.request_received = self.request_received.max(Whom::One);
    }

    pub(super) fn event_received(&mut self) {
        self.event_received = self.event_received.max(Whom::One);
    }

    /// The session has ended.
    pub(super) fn all_requests_received(&mut self) {
        self.request_received = Whom::All;
    }

    /// The session has ended.
    pub(super) fn all_events_received(&mut self) {
        self.event_received = Whom::All;
    }

    pub(super) fn phase_changed(&mut self) {
        self.phase_changed = Whom::All;
    }

    /// Without the lock.
    pub(super) fn run(self, signals: &Signals) {
        let notified = [
            (self.request_received, &signals.request_received),
            (self.event_received, &signals.event_received),
            (self.phase_changed, &signals.phase_changed),
        ];
        for (whom, signal) in notified {
            match whom {
                Whom::Nobody => {}
                // `notify(1)` would do nothing if somebody was told before and has not run yet.
                Whom::One => _ = signal.notify(1.additional()),
                Whom::All => _ = signal.notify(usize::MAX),
            }
        }
        for waker in self.wakers {
            waker.wake();
        }
    }
}
