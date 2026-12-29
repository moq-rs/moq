//! The clients of a server: how many there may be, and who waits for the next one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Wake, Waker};

/// Of clients that connect to us.
pub(in crate::transport) const MAX_CONNECTIONS: usize = 1024;

pub(in crate::transport) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// All tasks that wait for a client. Any of them may poll the future that they share.
#[derive(Debug, Default)]
pub(in crate::transport) struct Acceptors(Mutex<Vec<Waker>>);

impl Acceptors {
    pub(in crate::transport) fn register(&self, waker: &Waker) {
        let mut wakers = lock(&self.0);
        if !wakers.iter().any(|known| known.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }
}

impl Wake for Acceptors {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let wakers = std::mem::take(&mut *lock(&self.0));
        wakers.into_iter().for_each(Waker::wake);
    }
}

/// The place of a client below the limit.
#[derive(Debug)]
pub(in crate::transport) struct Guest(Arc<AtomicUsize>);

impl Guest {
    pub(in crate::transport) fn new(connections: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let count = connections.fetch_add(1, Ordering::Relaxed);
        let guest = Self(connections.clone()); // Gives the place back if there is none.
        (count < max).then_some(guest)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
