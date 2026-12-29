//! For unit tests: a runtime where nothing happens by itself, and a waker that counts.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use crate::runtime::{AsyncTimer, AsyncUdpSocket, ResolveHost, Runtime};

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The time stands still, and the test polls the tasks itself.
pub(crate) struct StillRuntime {
    now: Instant,
    tasks: Mutex<Vec<Task>>,
}

impl fmt::Debug for StillRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StillRuntime").finish_non_exhaustive()
    }
}

impl StillRuntime {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Instant::now(),
            tasks: Mutex::default(),
        })
    }

    /// The one that was spawned last.
    #[cfg(feature = "transport-quinn")]
    pub(crate) fn take_task(&self) -> Task {
        self.tasks.lock().unwrap().pop().unwrap()
    }
}

#[derive(Debug)]
struct Never;

impl AsyncTimer for Never {
    fn reset(&mut self, _: Instant) {}

    fn poll(&mut self, _: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }
}

impl Runtime for StillRuntime {
    fn spawn(&self, task: Task) {
        self.tasks.lock().unwrap().push(task);
    }

    fn wrap_udp_socket(&self, _: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn new_timer(&self, _: Instant) -> Box<dyn AsyncTimer> {
        Box::new(Never)
    }

    fn resolve_host(&self, _: &str, _: u16) -> ResolveHost {
        Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
    }

    fn now(&self) -> Instant {
        self.now
    }
}

/// Counts how often a task was woken.
#[derive(Debug, Default)]
pub(crate) struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Wakes {
    /// Since the last call.
    pub(crate) fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }

    pub(crate) fn poll<F: Future + ?Sized>(
        self: &Arc<Self>,
        future: Pin<&mut F>,
    ) -> Poll<F::Output> {
        self.with(|cx| future.poll(cx))
    }

    pub(crate) fn with<T>(self: &Arc<Self>, action: impl FnOnce(&mut Context<'_>) -> T) -> T {
        let waker = Waker::from(self.clone());
        action(&mut Context::from_waker(&waker))
    }
}

/// For what has to be ready at once.
#[track_caller]
pub(crate) fn now_or_never<T>(future: impl Future<Output = T>) -> T {
    match Arc::new(Wakes::default()).poll(std::pin::pin!(future)) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("it is not ready"),
    }
}
