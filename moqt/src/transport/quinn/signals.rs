use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use moqp::StreamId;

/// What can go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Signal {
    OpenUni,
    OpenBidi,
    NewUni,
    NewBidi,
    Datagram,
    /// The connection.
    Lost,
    Read(StreamId),
    Write(StreamId),
    /// The peer does not want a stream any more, or has all of it.
    Stopped(StreamId),
}

/// A future wakes only its task, and a session has thousands of them. So each gets a waker
/// of its own, which notes who it was.
#[derive(Debug, Default)]
pub(super) struct Signals(Arc<Mutex<Inner>>);

#[derive(Debug, Default)]
struct Inner {
    signals: Vec<Signal>,
    task: Option<Waker>,
}

struct SignalWaker {
    signal: Signal,
    signals: Arc<Mutex<Inner>>,
}

impl Wake for SignalWaker {
    /// `quinn` calls it under a lock of its own, so nothing here may call `quinn`.
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut inner = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
        inner.signals.push(self.signal);
        let task = inner.task.take();
        drop(inner);
        task.into_iter().for_each(Waker::wake);
    }
}

impl Signals {
    pub(super) fn waker(&self, signal: Signal) -> Waker {
        let signals = self.0.clone();
        Waker::from(Arc::new(SignalWaker { signal, signals }))
    }

    /// All since the last call. If there are none, the task is woken with the next one.
    pub(super) fn take(&self, cx: &mut Context<'_>) -> Vec<Signal> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.signals.is_empty() {
            inner.task = Some(cx.waker().clone());
        }
        std::mem::take(&mut inner.signals)
    }
}

/// Something of `quinn` that is polled only after its signal.
pub(super) struct Wait<T> {
    future: Option<Pin<Box<dyn Future<Output = T> + Send>>>,
    waker: Waker,
}

impl<T> fmt::Debug for Wait<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wait").finish_non_exhaustive()
    }
}

impl<T> Wait<T> {
    pub(super) fn new(waker: Waker) -> Self {
        Self {
            future: None,
            waker,
        }
    }

    pub(super) fn set(&mut self, future: impl Future<Output = T> + Send + 'static) {
        self.future = Some(Box::pin(future));
    }

    /// `None`: not yet, or it was ready before.
    pub(super) fn poll(&mut self) -> Option<T> {
        let future = self.future.as_mut()?;
        match future.as_mut().poll(&mut Context::from_waker(&self.waker)) {
            Poll::Ready(result) => {
                self.future = None;
                Some(result)
            }
            Poll::Pending => None,
        }
    }
}

/// For futures that hold nothing: what they wait for is known to `quinn`, also after this.
pub(super) fn poll_once<T>(waker: &Waker, future: impl Future<Output = T>) -> Poll<T> {
    std::pin::pin!(future).poll(&mut Context::from_waker(waker))
}
