//! A client or a server on a UDP socket: a task in the background, and the handle of
//! the application. They share the protocol, as `quinn` and `webrtc` do it.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use moqp::Timed;
use sansio::Protocol;

use crate::runtime::{AsyncTimer, AsyncUdpSocket, Runtime};
use crate::transport::Packet;

/// So many packets leave the protocol at a time.
const BATCH: usize = 64;

/// After so many rounds without a pause, other tasks get their turn.
const ROUNDS: usize = 8;

/// What the application has to look at.
#[derive(Debug)]
#[non_exhaustive]
pub enum UdpOutput<R, E> {
    /// Data plane: from `poll_read`.
    Data(R),
    /// Control plane: from `poll_event`.
    Event(E),
}

/// A `MoQClient` or a `MoQServer` that runs on a socket.
///
/// A task in the background moves the packets and keeps the time, also while the
/// application is busy. The application waits for `next`, and uses `with` for its data
/// and its commands.
///
/// Without the handle, the task closes the protocol, and ends when the peers know.
/// `close` also waits until they have been told, which a program should do before it
/// ends.
#[derive(Debug)]
pub struct UdpHandle<P> {
    shared: Arc<Mutex<Shared<P>>>,
    runtime: Arc<dyn Runtime>,
    local_addr: SocketAddr,
}

#[derive(Debug)]
struct Shared<P> {
    protocol: P,
    /// Set when the task sleeps.
    driver: Option<Waker>,
    /// Set when the application waits.
    application: Option<Waker>,
    /// The application did something, and the task has not looked since.
    has_input: bool,
    /// The handle is gone, or about to go.
    is_closing: bool,
    /// The end of the connections has left.
    has_said_so: bool,
    /// The task has ended.
    is_over: bool,
    /// Why, if it was not `is_closing`.
    error: Option<io::Error>,
}

fn lock<P>(shared: &Mutex<Shared<P>>) -> MutexGuard<'_, Shared<P>> {
    // Only a panic in `with` can poison it. That must not take the connection down.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<P> Shared<P> {
    fn wake_driver(&mut self) {
        self.has_input = true;
        if let Some(waker) = self.driver.take() {
            waker.wake();
        }
    }

    fn wake_application(&mut self) {
        if let Some(waker) = self.application.take() {
            waker.wake();
        }
    }

    fn end(&mut self) -> io::Error {
        let over = || io::Error::new(io::ErrorKind::NotConnected, "the UDP driver has stopped");
        self.error.take().unwrap_or_else(over)
    }
}

impl<P> UdpHandle<P> {
    /// Runs `protocol` on a socket of this runtime, or on one that is not of this
    /// world.
    pub fn spawn<W, E>(
        runtime: Arc<dyn Runtime>,
        socket: Box<dyn AsyncUdpSocket>,
        protocol: P,
    ) -> io::Result<Self>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant> + Send + 'static,
        W: 'static,
        E: 'static,
    {
        let local_addr = socket.local_addr()?;
        let shared = Arc::new(Mutex::new(Shared {
            protocol,
            driver: None,
            application: None,
            has_input: false,
            is_closing: false,
            has_said_so: false,
            is_over: false,
            error: None,
        }));
        runtime.spawn(Box::pin(UdpDriver {
            shared: shared.clone(),
            timer: None,
            armed: None,
            runtime: runtime.clone(),
            socket,
            outgoing: VecDeque::new(),
            incoming: Vec::new(),
            is_closed: false,
            input: PhantomData,
        }));
        Ok(Self {
            shared,
            runtime,
            local_addr,
        })
    }

    /// With a new socket on this address, for a server.
    pub fn bind<W, E>(runtime: Arc<dyn Runtime>, local: SocketAddr, protocol: P) -> io::Result<Self>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant> + Send + 'static,
        W: 'static,
        E: 'static,
    {
        let socket = runtime.wrap_udp_socket(UdpSocket::bind(local)?)?;
        Self::spawn(runtime, socket, protocol)
    }

    /// With a new socket on any free port, to talk to `remote`.
    pub fn connect_to<W, E>(
        runtime: Arc<dyn Runtime>,
        remote: SocketAddr,
        protocol: P,
    ) -> io::Result<Self>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant> + Send + 'static,
        W: 'static,
        E: 'static,
    {
        let any: IpAddr = match remote {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        Self::bind(runtime, (any, 0).into(), protocol)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Does something with the protocol, at the time that it gets as well. What comes
    /// of it is sent at once. An error of a command is known here and now.
    ///
    /// Meanwhile the connections stand still, so do not wait in there.
    pub fn with<T>(&self, action: impl FnOnce(&mut P, Instant) -> T) -> T {
        let mut shared = lock(&self.shared);
        let result = action(&mut shared.protocol, self.runtime.now());
        shared.wake_driver();
        result
    }

    /// Waits for the next thing that the application has to look at. If the future is
    /// dropped before, nothing is lost.
    ///
    /// What the application does not fetch stays in the protocol, which then slows the
    /// peer down.
    ///
    /// An error comes from the socket. Nothing follows it.
    pub async fn next<W, E>(&mut self) -> io::Result<UdpOutput<P::Rout, P::Eout>>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
    {
        poll_fn(|cx| {
            let mut shared = lock(&self.shared);
            let output = if let Some(event) = shared.protocol.poll_event() {
                UdpOutput::Event(event)
            } else if let Some(data) = shared.protocol.poll_read() {
                UdpOutput::Data(data)
            } else if shared.is_over {
                return Poll::Ready(Err(shared.end()));
            } else {
                shared.application = Some(cx.waker().clone());
                return Poll::Pending;
            };
            shared.wake_driver(); // Now the peer may send more.
            Poll::Ready(Ok(output))
        })
        .await
    }

    /// Ends all connections, and waits until the peers have been told. They may be
    /// gone, so nobody waits for an answer.
    pub async fn close(self) -> io::Result<()> {
        lock(&self.shared).is_closing = true;
        lock(&self.shared).wake_driver();
        poll_fn(|cx| {
            let mut shared = lock(&self.shared);
            if shared.has_said_so {
                return Poll::Ready(Ok(()));
            }
            if shared.is_over {
                return Poll::Ready(Err(shared.end()));
            }
            shared.application = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

impl<P> Drop for UdpHandle<P> {
    fn drop(&mut self) {
        let mut shared = lock(&self.shared);
        shared.is_closing = true;
        shared.wake_driver();
    }
}

/// The task. `W` and `E` are what the application gives to `P`.
struct UdpDriver<P, W, E> {
    /// Never locked during a system call.
    shared: Arc<Mutex<Shared<P>>>,
    runtime: Arc<dyn Runtime>,
    socket: Box<dyn AsyncUdpSocket>,
    timer: Option<Box<dyn AsyncTimer>>,
    /// What the timer is set to.
    armed: Option<Instant>,
    /// The socket did not take them yet.
    outgoing: VecDeque<Packet>,
    incoming: Vec<Packet>,
    is_closed: bool,
    input: PhantomData<fn(W, E)>,
}

/// It holds nothing that has to stay where it is.
impl<P, W, E> Unpin for UdpDriver<P, W, E> {}

impl<P, W, E> Future for UdpDriver<P, W, E>
where
    P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        for _ in 0..ROUNDS {
            match self.round(cx) {
                Ok(Round::Over) => {
                    self.end(None);
                    return Poll::Ready(());
                }
                Ok(Round::Waits) => return Poll::Pending,
                Ok(Round::GoesOn) => {}
                Err(error) => {
                    self.end(Some(error));
                    return Poll::Ready(());
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Also if the runtime has thrown the task away: nobody may wait for it then.
impl<P, W, E> Drop for UdpDriver<P, W, E> {
    fn drop(&mut self) {
        self.end(None);
    }
}

impl<P, W, E> UdpDriver<P, W, E> {
    fn end(&self, error: Option<io::Error>) {
        let mut shared = lock(&self.shared);
        shared.is_over = true;
        shared.error = shared.error.take().or(error);
        shared.wake_application();
    }
}

enum Round {
    GoesOn,
    /// Something will wake the task.
    Waits,
    Over,
}

impl<P, W, E> UdpDriver<P, W, E>
where
    P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
{
    /// Everything has its turn in each round, so nothing can keep the others waiting.
    fn round(&mut self, cx: &mut Context<'_>) -> io::Result<Round> {
        let has_more = self.fetch();
        let is_blocked = self.send(cx);
        let has_received = self.receive(cx)?;

        let mut shared = lock(&self.shared);
        let now = self.runtime.now();
        for packet in self.incoming.drain(..) {
            if shared
                .protocol
                .handle_read(Timed::new(now, packet))
                .is_err()
            {
                log::error!("a packet was refused");
            }
        }
        let deadline = shared.protocol.poll_timeout();
        let is_due = deadline.is_some_and(|deadline| {
            deadline <= now
                || poll_timer(
                    &mut self.timer,
                    &mut self.armed,
                    &*self.runtime,
                    deadline,
                    cx,
                )
        });
        if is_due {
            // The timer may be a little early.
            let now = deadline.map_or(now, |deadline| now.max(deadline));
            if shared.protocol.handle_timeout(now).is_err() {
                log::error!("a timeout was refused");
            }
        }
        if has_received || is_due {
            shared.wake_application();
        }
        if has_received || is_due || shared.has_input || (has_more && !is_blocked) {
            return Ok(Round::GoesOn);
        }
        if self.is_closed && !is_blocked {
            shared.has_said_so = true;
            shared.wake_application();
            // Until then, late packets of the peers get the same answer.
            if deadline.is_none() {
                return Ok(Round::Over);
            }
        }
        shared.driver = Some(cx.waker().clone());
        Ok(Round::Waits)
    }

    /// `true`: there may be more.
    fn fetch(&mut self) -> bool {
        let mut shared = lock(&self.shared);
        shared.has_input = false;
        if shared.is_closing && !self.is_closed {
            self.is_closed = true;
            if shared.protocol.close(self.runtime.now()).is_err() {
                log::error!("the protocol did not close");
            }
        }
        while self.outgoing.len() < BATCH {
            let Some(packet) = shared.protocol.poll_write() else {
                return false;
            };
            self.outgoing.push_back(packet.message);
        }
        true
    }

    /// `true`: the socket wakes the task when it takes more.
    fn send(&mut self, cx: &mut Context<'_>) -> bool {
        while let Some(packet) = self.outgoing.front() {
            match self.socket.poll_send(cx, packet) {
                Poll::Pending => return true,
                Poll::Ready(Ok(())) => {}
                // It is as if the network had lost it. The peer may be gone, or the
                // buffers are full.
                Poll::Ready(Err(error)) => log::debug!("a packet was not sent: {error}"),
            }
            self.outgoing.pop_front();
        }
        false
    }

    /// `false`: the socket wakes the task when there is something.
    fn receive(&mut self, cx: &mut Context<'_>) -> io::Result<bool> {
        match self.socket.poll_recv(cx, &mut self.incoming) {
            Poll::Pending => Ok(false),
            Poll::Ready(Ok(())) => Ok(true),
            Poll::Ready(Err(error)) => match error.kind() {
                // Somebody has no socket there. Anybody can say that, so QUIC has to
                // find out itself.
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::Interrupted => Ok(true),
                _ => Err(error),
            },
        }
    }
}

/// `true`: it is time.
fn poll_timer(
    timer: &mut Option<Box<dyn AsyncTimer>>,
    armed: &mut Option<Instant>,
    runtime: &dyn Runtime,
    deadline: Instant,
    cx: &mut Context<'_>,
) -> bool {
    let timer = timer.get_or_insert_with(|| runtime.new_timer(deadline));
    if *armed != Some(deadline) {
        timer.reset(deadline);
        *armed = Some(deadline);
    }
    let is_due = timer.poll(cx).is_ready();
    if is_due {
        *armed = None;
    }
    is_due
}
