//! A runtime of our own, with its own clock, network and executor. The same program
//! always does the same on it. It polls a task only when something has woken it, so a
//! forgotten waker shows.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use moqt::udp::{RecvMeta, Transmit};
use moqt::{AsyncTimer, AsyncUdpSocket, Runtime, UdpPoller};

use crate::network::{Link, Packet, Pipe, Rng};

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Nothing here takes longer.
const LIMIT: Duration = Duration::from_secs(1000);

/// Datagrams that a socket takes at once, and that it joins into one message, as Linux
/// does.
const SEGMENTS: usize = 8;

/// Of the future that `block_on` gets.
const MAIN: u64 = 0;

pub struct World {
    pub now: Instant,
    /// The clock is the one of the system, for a library that reads that itself.
    is_real: bool,
    /// What the next call of `poll_recv` finds at this socket.
    pub error: Option<(SocketAddr, io::ErrorKind)>,
    /// Every so many times, the socket takes no packet for a millisecond.
    pub block_every: Option<u64>,
    pub times_blocked: u64,
    /// More than one datagram at once.
    pub batches_sent: u64,
    pub batches_received: u64,
    /// From one address to another. Without an entry, it is a `Link::default()`.
    pub pipes: BTreeMap<(SocketAddr, SocketAddr), Pipe>,

    /// Who waits for a packet at each socket.
    sockets: BTreeMap<SocketAddr, Option<Waker>>,
    attempts: u64,
    alarms: BTreeSet<(Instant, u64)>,
    timers: BTreeMap<u64, Waker>,
    next_timer: u64,
    spawned: Vec<Task>,
}

struct Inner {
    world: Mutex<World>,
    /// For a library that spawns its own tasks. Its clock only moves with ours.
    tokio: Option<tokio::runtime::Runtime>,
    tasks: Mutex<Tasks>,
    ready: Arc<Mutex<BTreeSet<u64>>>,
}

#[derive(Default)]
struct Tasks {
    tasks: BTreeMap<u64, Task>,
    last: u64,
}

struct Ready {
    id: u64,
    ready: Arc<Mutex<BTreeSet<u64>>>,
}

impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.ready.lock().unwrap().insert(self.id);
    }
}

impl World {
    fn pipes_to(&mut self, local: SocketAddr) -> impl Iterator<Item = &mut Pipe> {
        let pipes = self.pipes.iter_mut();
        pipes
            .filter(move |((_, to), _)| *to == local)
            .map(|(_, pipe)| pipe)
    }

    /// The next thing that wakes somebody.
    fn next(&self) -> Option<Instant> {
        let timer = self.alarms.first().map(|(at, _)| *at);
        let pipes = self.pipes.iter();
        let arrivals = pipes.filter_map(|((_, to), pipe)| {
            let is_open = self.sockets.contains_key(to);
            pipe.next_arrival().filter(|_| is_open)
        });
        arrivals.chain(timer).min()
    }

    fn advance_to(&mut self, now: Instant) {
        self.now = self.now.max(now);
        let now = self.now;
        while let Some(&(at, id)) = self.alarms.first()
            && at <= now
        {
            self.alarms.pop_first();
            self.timers.remove(&id).unwrap().wake();
        }
        for ((_, to), pipe) in &self.pipes {
            if pipe.next_arrival().is_some_and(|at| at <= now)
                && let Some(waiting) = self.sockets.get_mut(to)
            {
                let waker = waiting.take();
                waker.expect("a packet waits, and nobody looks").wake();
            }
        }
        // What goes to a socket that is gone.
        let sockets = &self.sockets;
        for ((_, to), pipe) in &mut self.pipes {
            if !sockets.contains_key(to) {
                while pipe.receive(now).is_some() {}
            }
        }
    }

    fn set_alarm(&mut self, at: Instant, waker: Waker) -> u64 {
        self.next_timer += 1;
        self.alarms.insert((at, self.next_timer));
        self.timers.insert(self.next_timer, waker);
        self.next_timer
    }
}

#[derive(Clone)]
pub struct TestRuntime(Arc<Inner>);

impl fmt::Debug for TestRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestRuntime")
    }
}

/// `tokio` does not say when its next timer is due, so it gets to look this often.
const TICK: Duration = Duration::from_millis(2);

/// Everything that can go on there, also what one task wakes in another.
fn run_ready(tokio: &tokio::runtime::Runtime) {
    tokio.block_on(async {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    });
}

impl TestRuntime {
    pub fn new() -> Self {
        Self::build(None)
    }

    pub fn with_tokio() -> Self {
        let mut tokio = tokio::runtime::Builder::new_current_thread();
        let tokio = tokio.enable_time().start_paused(true).build();
        Self::build(Some(tokio.unwrap()))
    }

    fn build(tokio: Option<tokio::runtime::Runtime>) -> Self {
        let world = World {
            now: Instant::now(), // Only the time since then is used.
            is_real: false,
            error: None,
            block_every: None,
            times_blocked: 0,
            batches_sent: 0,
            batches_received: 0,
            pipes: BTreeMap::new(),
            sockets: BTreeMap::new(),
            attempts: 0,
            alarms: BTreeSet::new(),
            timers: BTreeMap::new(),
            next_timer: 0,
            spawned: Vec::new(),
        };
        Self(Arc::new(Inner {
            world: Mutex::new(world),
            tokio,
            tasks: Mutex::default(),
            ready: Arc::default(),
        }))
    }

    /// It waits until something happens, instead of moving its clock. So its programs do
    /// not always do the same.
    pub fn in_real_time() -> Self {
        let this = Self::new();
        this.world().is_real = true;
        this
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.0.world.lock().unwrap()
    }

    /// Those that have not ended.
    pub fn tasks(&self) -> usize {
        self.0.tasks.lock().unwrap().tasks.len() + self.world().spawned.len()
    }

    /// As when a runtime shuts down.
    pub fn drop_tasks(&self) {
        let spawned = std::mem::take(&mut self.world().spawned);
        drop(spawned);
        let tasks = std::mem::take(&mut self.0.tasks.lock().unwrap().tasks);
        drop(tasks);
    }

    /// Runs this future and all tasks until it is ready.
    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        self.wake(MAIN);
        let result = self.run(|cx, _| match future.as_mut().poll(cx) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        });
        result.expect("all sleep, and nothing will wake them")
    }

    /// Until all tasks have ended, also those that nobody waits for.
    pub fn finish(&self) {
        self.wake(MAIN);
        let result = self.run(|_, tasks| (tasks == 0).then_some(()));
        assert!(result.is_some(), "a task sleeps, and nothing will wake it");
        if let Some(tokio) = &self.0.tokio {
            run_ready(tokio); // Those that were cancelled last are still there.
            // If a session was dropped outside of `tokio`, its library may have found
            // `smol`, which has threads of its own and the real clock.
            for _ in 0..1000 {
                if self.world().sockets.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
                run_ready(tokio);
            }
        }
        assert!(self.world().sockets.is_empty());
    }

    pub fn run_for(&self, duration: Duration) {
        self.block_on(self.sleep(duration));
    }

    fn wake(&self, id: u64) {
        self.0.ready.lock().unwrap().insert(id);
    }

    fn poll_task<T>(&self, id: u64, poll: impl FnOnce(&mut Context<'_>) -> T) -> T {
        let ready = self.0.ready.clone();
        let waker = Waker::from(Arc::new(Ready { id, ready }));
        poll(&mut Context::from_waker(&waker))
    }

    /// `main` gets the number of tasks, and is polled after each round of them.
    /// `None`: nothing happens any more.
    fn run<T>(&self, mut main: impl FnMut(&mut Context<'_>, usize) -> Option<T>) -> Option<T> {
        let tokio = self.0.tokio.as_ref();
        let _guard = tokio.map(tokio::runtime::Runtime::enter);
        let mut steps_at_this_time = 0;
        let limit = self.now() + LIMIT;
        loop {
            let spawned = std::mem::take(&mut self.world().spawned);
            {
                let mut tasks = self.0.tasks.lock().unwrap();
                for task in spawned {
                    tasks.last += 1;
                    let id = tasks.last;
                    tasks.tasks.insert(id, task);
                    self.wake(id);
                }
            }
            let mut ready = std::mem::take(&mut *self.0.ready.lock().unwrap());
            if let Some(tokio) = tokio
                && ready.is_empty()
            {
                run_ready(tokio);
                ready = std::mem::take(&mut *self.0.ready.lock().unwrap());
            }
            if ready.is_empty() {
                let mut next = self.world().next()?;
                if let Some(tokio) = tokio {
                    let now = self.now();
                    next = next.min(now + TICK);
                    let duration = next.saturating_duration_since(now);
                    tokio.block_on(tokio::time::advance(duration));
                }
                assert!(next < limit, "it does not come to an end");
                if next > self.world().now {
                    steps_at_this_time = 0;
                }
                let is_real = self.world().is_real;
                if is_real {
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
                let now = if is_real { Instant::now() } else { next };
                self.world().advance_to(now);
                continue;
            }
            steps_at_this_time += 1;
            assert!(steps_at_this_time < 100_000, "the time stands still");
            for id in ready.into_iter().filter(|id| *id != MAIN) {
                let task = self.0.tasks.lock().unwrap().tasks.remove(&id);
                let Some(mut task) = task else {
                    continue;
                };
                // It may drop much when it ends, so nothing is locked.
                if self.poll_task(id, |cx| task.as_mut().poll(cx)).is_pending() {
                    self.0.tasks.lock().unwrap().tasks.insert(id, task);
                }
            }
            let tasks = self.tasks();
            if let Some(result) = self.poll_task(MAIN, |cx| main(cx, tasks)) {
                return Some(result);
            }
        }
    }

    pub fn socket(&self, local: SocketAddr) -> Arc<TestSocket> {
        self.world().sockets.insert(local, None);
        let runtime = self.clone();
        Arc::new(TestSocket { runtime, local })
    }

    pub fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
        self.sleep_until(self.now() + duration)
    }

    pub fn sleep_until(&self, at: Instant) -> impl Future<Output = ()> + Send + 'static {
        let mut timer = self.new_timer(at);
        std::future::poll_fn(move |cx| timer.as_mut().poll(cx))
    }
}

impl Runtime for TestRuntime {
    fn spawn(&self, task: Task) {
        self.world().spawned.push(task);
        self.wake(MAIN);
    }

    fn wrap_udp_socket(&self, _: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn new_timer(&self, deadline: Instant) -> Pin<Box<dyn AsyncTimer>> {
        Box::pin(TestTimer {
            runtime: self.clone(),
            deadline,
            alarm: None,
        })
    }

    fn now(&self) -> Instant {
        let world = self.world();
        if world.is_real {
            Instant::now()
        } else {
            world.now
        }
    }
}

#[derive(Debug)]
pub struct TestSocket {
    runtime: TestRuntime,
    local: SocketAddr,
}

impl TestSocket {
    /// One message.
    pub async fn receive(&self) -> Vec<u8> {
        let mut buffer = vec![0; 65_536];
        let mut metas = [RecvMeta::default()];
        std::future::poll_fn(|cx| {
            self.poll_recv(cx, &mut [IoSliceMut::new(&mut buffer)], &mut metas)
        })
        .await
        .unwrap();
        buffer.truncate(metas[0].len);
        buffer
    }

    pub fn send(&self, destination: SocketAddr, contents: &[u8]) {
        let transmit = Transmit {
            destination,
            ecn: None,
            contents,
            segment_size: None,
            src_ip: None,
        };
        self.try_send(&transmit).unwrap();
    }
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        self.runtime.world().sockets.remove(&self.local);
    }
}

impl AsyncUdpSocket for TestSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(TestPoller {
            runtime: self.runtime.clone(),
        })
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        let mut world = self.runtime.world();
        let now = world.now;
        if !world.sockets.contains_key(&transmit.destination) {
            return Ok(()); // Lost, as with the real runtimes.
        }
        let size = transmit.segment_size.unwrap_or(transmit.contents.len());
        let datagrams = transmit.contents.chunks(size);
        assert!(datagrams.len() <= SEGMENTS);
        world.batches_sent += u64::from(datagrams.len() > 1);
        let path = (self.local, transmit.destination);
        let pipe = world.pipes.entry(path);
        let pipe = pipe.or_insert_with(|| Pipe::new(now, Link::default(), Rng(1)));
        for contents in datagrams {
            let packet = Packet {
                from: self.local,
                ecn: transmit.ecn,
                contents: contents.to_vec(),
            };
            pipe.send(now, packet);
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        buffers: &mut [IoSliceMut<'_>],
        metas: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut world = self.runtime.world();
        if let Some((_, error)) = world.error.take_if(|(at, _)| *at == self.local) {
            if error != io::ErrorKind::ConnectionReset {
                world.sockets.remove(&self.local); // Nobody will read it any more.
            }
            return Poll::Ready(Err(error.into()));
        }
        let now = world.now;
        let mut pipes = world.pipes_to(self.local);
        let Some(pipe) = pipes.find(|pipe| pipe.peek(now).is_some()) else {
            drop(pipes);
            world.sockets.insert(self.local, Some(cx.waker().clone()));
            return Poll::Pending;
        };
        let first = pipe.receive(now).unwrap();
        let stride = first.contents.len();
        let (from, ecn) = (first.from, first.ecn);
        let mut message = first.contents;
        // Others follow in the same message if they have the same size. The last one may
        // be shorter.
        while message.len() % stride == 0
            && message.len() < SEGMENTS * stride
            && let Some(next) = pipe.peek(now)
            && next.contents.len() <= stride
            && next.ecn == ecn
        {
            message.extend(pipe.receive(now).unwrap().contents);
        }
        drop(pipes);
        world.batches_received += u64::from(message.len() > stride);
        buffers[0][..message.len()].copy_from_slice(&message);
        let mut meta = RecvMeta::default();
        (meta.addr, meta.len) = (from, message.len());
        (meta.stride, meta.ecn) = (stride, ecn);
        metas[0] = meta;
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn max_transmit_segments(&self) -> usize {
        SEGMENTS
    }

    fn max_receive_segments(&self) -> usize {
        SEGMENTS
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct TestPoller {
    runtime: TestRuntime,
}

impl UdpPoller for TestPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut world = self.runtime.world();
        world.attempts += 1;
        if let Some(every) = world.block_every
            && world.attempts.is_multiple_of(every)
        {
            world.times_blocked += 1;
            let at = world.now + Duration::from_millis(1);
            world.set_alarm(at, cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }
}

#[derive(Debug)]
struct TestTimer {
    runtime: TestRuntime,
    deadline: Instant,
    /// Set in the world.
    alarm: Option<(Instant, u64)>,
}

impl TestTimer {
    fn unset(&mut self, world: &mut World) {
        if let Some(alarm) = self.alarm.take()
            && world.alarms.remove(&alarm)
        {
            world.timers.remove(&alarm.1);
        }
    }
}

impl AsyncTimer for TestTimer {
    fn reset(mut self: Pin<&mut Self>, deadline: Instant) {
        let runtime = self.runtime.clone();
        self.unset(&mut runtime.world());
        self.deadline = deadline;
    }

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let runtime = self.runtime.clone();
        let mut world = runtime.world();
        self.unset(&mut world);
        if self.deadline <= world.now {
            return Poll::Ready(());
        }
        let id = world.set_alarm(self.deadline, cx.waker().clone());
        self.alarm = Some((self.deadline, id));
        Poll::Pending
    }
}

impl Drop for TestTimer {
    fn drop(&mut self) {
        let runtime = self.runtime.clone();
        self.unset(&mut runtime.world());
    }
}

pub enum Either<A, B> {
    First(A),
    Second(B),
}

/// The one that is ready first. The other one is dropped.
pub async fn select<A, B>(
    first: impl Future<Output = A>,
    second: impl Future<Output = B>,
) -> Either<A, B> {
    let (mut first, mut second) = (pin!(first), pin!(second));
    std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = first.as_mut().poll(cx) {
            return Poll::Ready(Either::First(result));
        }
        second.as_mut().poll(cx).map(Either::Second)
    })
    .await
}

/// `None`: it takes longer.
pub async fn timeout<T>(
    runtime: &TestRuntime,
    duration: Duration,
    future: impl Future<Output = T>,
) -> Option<T> {
    match select(future, runtime.sleep(duration)).await {
        Either::First(result) => Some(result),
        Either::Second(()) => None,
    }
}

/// From one task to another.
pub struct Slot<T>(Mutex<(Option<T>, Option<Waker>)>);

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self(Mutex::new((None, None)))
    }
}

impl<T> Slot<T> {
    pub fn set(&self, value: T) {
        let mut inner = self.0.lock().unwrap();
        inner.0 = Some(value);
        if let Some(waker) = inner.1.take() {
            waker.wake();
        }
    }

    pub async fn get(&self) -> T {
        std::future::poll_fn(|cx| {
            let mut inner = self.0.lock().unwrap();
            if let Some(value) = inner.0.take() {
                return Poll::Ready(value);
            }
            inner.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}
