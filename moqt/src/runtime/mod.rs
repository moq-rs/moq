//! What this crate needs from an async runtime: tasks, sockets, timers, the clock and
//! the addresses of a host. Nothing else in this crate touches a runtime.
//!
//! The features only add runtimes: `runtime-tokio` adds `TokioRuntime`. Several can be
//! on at once, and one program can use a different one for each transport. For another
//! runtime, implement [`Runtime`]. It can also be one for tests, with a clock and a
//! network of its own.

#[cfg(feature = "runtime-tokio")]
mod tokio;

use std::fmt::Debug;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

#[cfg(feature = "runtime-tokio")]
pub use self::tokio::TokioRuntime;

/// What [`Runtime::resolve_host`] returns. It holds nothing of the runtime.
pub type ResolveHost = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;

/// An async runtime.
pub trait Runtime: Debug + Send + Sync + 'static {
    /// Runs a task in the background until it ends.
    fn spawn(&self, task: Pin<Box<dyn Future<Output = ()> + Send>>);

    /// The socket is bound already, and has the options that the application wants.
    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>>;

    fn new_timer(&self, deadline: Instant) -> Box<dyn AsyncTimer>;

    /// The addresses of a host, by its name. The best one comes first.
    fn resolve_host(&self, host: &str, port: u16) -> ResolveHost;

    /// The clock that the timers follow. The core never reads one: this is the only
    /// time that it learns.
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// One UDP datagram, to or from the network.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Packet {
    /// Where it comes from, or goes to.
    pub remote: SocketAddr,
    /// Our own address, if it is known. A server with many addresses has to answer
    /// from the one that the client has used.
    pub local_ip: Option<IpAddr>,
    pub ecn: Option<EcnCodepoint>,
    pub contents: Vec<u8>,
}

impl Packet {
    pub fn new(remote: SocketAddr, contents: Vec<u8>) -> Self {
        Self {
            remote,
            local_ip: None,
            ecn: None,
            contents,
        }
    }
}

/// The ECN field of an IP header (RFC 3168), if it is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EcnCodepoint {
    Ect0,
    Ect1,
    /// The network is congested.
    Ce,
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

/// A timer that is made when it is needed first.
#[derive(Debug, Default)]
pub(crate) struct Alarm {
    timer: Option<Box<dyn AsyncTimer>>,
    /// What it is set to.
    deadline: Option<Instant>,
}

impl Alarm {
    /// Returns the time when `deadline` has come. Otherwise it wakes the task then.
    pub(crate) fn poll(
        &mut self,
        runtime: &dyn Runtime,
        deadline: Option<Instant>,
        cx: &mut Context<'_>,
    ) -> Option<Instant> {
        let deadline = deadline?;
        let now = runtime.now();
        if deadline > now {
            let timer = self
                .timer
                .get_or_insert_with(|| runtime.new_timer(deadline));
            if self.deadline != Some(deadline) {
                timer.reset(deadline);
                self.deadline = Some(deadline);
            }
            if timer.poll(cx).is_pending() {
                return None;
            }
        }
        self.deadline = None;
        // The timer may be a little early.
        Some(now.max(deadline))
    }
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
