//! What the UDP driver needs from an async runtime: tasks, sockets, timers and the
//! clock. Nothing else in this crate touches a runtime.
//!
//! The features only add runtimes: `runtime-tokio` adds `TokioRuntime`. Several can be
//! on at once, and one program can use a different one for each socket. For another
//! runtime, implement [`Runtime`]. It can also be one for tests, with a clock and a
//! network of its own.

#[cfg(feature = "runtime-tokio")]
mod tokio;

use std::fmt::Debug;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use crate::transport::Packet;

#[cfg(feature = "runtime-tokio")]
pub use self::tokio::TokioRuntime;

/// An async runtime.
pub trait Runtime: Debug + Send + Sync + 'static {
    /// Runs a task in the background until it ends.
    fn spawn(&self, task: Pin<Box<dyn Future<Output = ()> + Send>>);

    /// The socket is bound already, and has the options that the application wants.
    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>>;

    fn new_timer(&self, deadline: Instant) -> Box<dyn AsyncTimer>;

    /// The clock that the timers follow. The core never reads one: this is the only
    /// time that it learns.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A UDP socket. It is polled, so that no packet costs a future on the heap. After
/// `Poll::Pending`, it wakes the task when trying again makes sense. Receiving and
/// sending wait independently of each other.
pub trait AsyncUdpSocket: Debug + Send + 'static {
    /// Adds one packet or more. Errors that concern only one peer, such as
    /// `ConnectionRefused` and `ConnectionReset`, do no harm. After any other, the
    /// socket is not used any more.
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        packets: &mut Vec<Packet>,
    ) -> Poll<io::Result<()>>;

    /// `Poll::Pending`: the packet was not sent, and has to come again.
    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &Packet) -> Poll<io::Result<()>>;

    fn local_addr(&self) -> io::Result<SocketAddr>;
}

/// A timer that can be set again and again: nearly every packet moves the deadline.
pub trait AsyncTimer: Debug + Send + 'static {
    fn reset(&mut self, deadline: Instant);

    /// Ready when the deadline has come. After `Poll::Pending`, it wakes the task then.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()>;
}

/// One of the runtimes that the features have added, for programs that do not care.
/// `None`: there is none.
pub fn default_runtime() -> Option<Arc<dyn Runtime>> {
    #[cfg(feature = "runtime-tokio")]
    let runtime: Option<Arc<dyn Runtime>> = Some(Arc::new(TokioRuntime::new()));
    #[cfg(not(feature = "runtime-tokio"))]
    let runtime = None;
    runtime
}
