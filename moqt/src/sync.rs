//! A mutex whose owner wakes tasks only when it is free again. Otherwise they would run
//! into it at once.

use std::sync::{Mutex, PoisonError};
use std::task::Waker;

/// What wants to be woken. Part of the state behind a `Shared`.
pub(crate) trait Wakes {
    fn take_wakers(&mut self) -> Vec<Waker>;
}

#[derive(Debug)]
pub(crate) struct Shared<S>(Mutex<S>);

impl<S: Wakes> Shared<S> {
    pub(crate) fn new(state: S) -> Self {
        Self(Mutex::new(state))
    }

    /// Do not wait in `action`, and do not drop anything there that may come back here.
    pub(crate) fn with<T>(&self, action: impl FnOnce(&mut S) -> T) -> T {
        // Only a panic of the application can poison it: one in `MoQSession::with`. That
        // must not take the connection down.
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let result = action(&mut state);
        let wakers = state.take_wakers();
        drop(state);
        wakers.into_iter().for_each(Waker::wake);
        result
    }
}

/// For things that several tasks may wait for. Each task is in there once.
pub(crate) fn register(wakers: &mut Vec<Waker>, waker: &Waker) {
    if !wakers.iter().any(|known| known.will_wake(waker)) {
        wakers.push(waker.clone());
    }
}
