//! `UdpHandle` on a runtime of our own, with its own clock, network and executor. It
//! polls a task only when something has woken it, so a forgotten waker shows.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqt::proto::{
    BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Event, FullTrackName,
    ObjectHeader, RequestId, SubgroupIdFormat, SubscribeOk, SubscribeRequest, Timed, TrackData,
    TrackItem, TrackNamespace, Version,
};
use moqt::transport::quinn::QuinnTransport;
use moqt::{
    AsyncTimer, AsyncUdpSocket, MoQClient, MoQServer, Packet, Runtime, UdpHandle, UdpOutput,
};
use rstest::rstest;
use sansio::Protocol;

use crate::simulation::{CLIENT, Options, SERVER, Simulation};

const DELAY: Duration = Duration::from_millis(10);
const SIZE: usize = 200_000;

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

struct World {
    now: Instant,
    /// Not begun yet.
    spawned: Vec<Task>,
    mailboxes: BTreeMap<SocketAddr, Mailbox>,
    /// By the number of the timer: one waker each.
    timers: BTreeMap<u64, (Instant, Waker)>,
    /// Who waits until there is room to send.
    blocked: Vec<(Instant, Waker)>,
    attempts: u64,
    times_blocked: u64,
    next_timer: u64,
    /// What the next call of `poll_recv` finds.
    error: Option<io::ErrorKind>,
    /// Happens in the next call of `poll_recv`, as if another thread did it.
    meanwhile: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Debug, Default)]
struct Mailbox {
    packets: VecDeque<(Instant, Packet)>,
    waker: Option<Waker>,
}

impl World {
    /// The next thing that wakes somebody.
    fn next(&self) -> Option<Instant> {
        let timers = self.timers.values().map(|(at, _)| *at);
        let blocked = self.blocked.iter().map(|(at, _)| *at);
        let mailboxes = self.mailboxes.values().filter(|m| m.waker.is_some());
        let arrivals = mailboxes.filter_map(|m| Some(m.packets.front()?.0));
        timers.chain(blocked).chain(arrivals).min()
    }

    fn advance_to(&mut self, now: Instant) {
        self.now = self.now.max(now);
        let now = self.now;
        self.timers.retain(|_, (at, waker)| {
            let is_due = *at <= now;
            if is_due {
                waker.wake_by_ref();
            }
            !is_due
        });
        for (_, waker) in self.blocked.extract_if(.., |(at, _)| *at <= now) {
            waker.wake();
        }
        for mailbox in self.mailboxes.values_mut() {
            if mailbox.packets.front().is_some_and(|(at, _)| *at <= now)
                && let Some(waker) = mailbox.waker.take()
            {
                waker.wake();
            }
        }
    }
}

#[derive(Clone)]
struct TestRuntime(Arc<Mutex<World>>);

impl fmt::Debug for TestRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestRuntime")
    }
}

impl TestRuntime {
    fn new(now: Instant) -> Self {
        Self(Arc::new(Mutex::new(World {
            now,
            spawned: Vec::new(),
            mailboxes: BTreeMap::new(),
            timers: BTreeMap::new(),
            blocked: Vec::new(),
            attempts: 0,
            times_blocked: 0,
            next_timer: 0,
            error: None,
            meanwhile: None,
        })))
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }

    /// Runs the tasks until all have ended, also those that nobody waits for.
    fn run(&self) {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let mut tasks: Vec<(Task, Arc<Flag>)> = Vec::new();
        for _ in 0..100_000 {
            let spawned = std::mem::take(&mut self.world().spawned);
            let spawned = spawned.into_iter();
            tasks.extend(spawned.map(|task| (task, Arc::new(Flag(AtomicBool::new(true))))));
            if tasks.is_empty() {
                return;
            }
            let mut has_run = false;
            tasks.retain_mut(|(task, flag)| {
                if !flag.0.swap(false, Ordering::Relaxed) {
                    return true;
                }
                has_run = true;
                let waker = Waker::from(flag.clone());
                let mut cx = Context::from_waker(&waker);
                task.as_mut().poll(&mut cx).is_pending()
            });
            if !has_run {
                let mut world = self.world();
                let now = world.now;
                for mailbox in world.mailboxes.values() {
                    let is_forgotten = mailbox.waker.is_none()
                        && mailbox.packets.front().is_some_and(|(at, _)| *at <= now);
                    assert!(!is_forgotten, "a packet waits, and nobody looks");
                }
                let next = world.next().expect("all sleep, and nothing will wake them");
                world.advance_to(next);
            }
        }
        panic!("it does not come to an end");
    }

    fn socket(&self, local: &str) -> Box<TestSocket> {
        let local = local.parse().unwrap();
        self.world().mailboxes.insert(local, Mailbox::default());
        let runtime = self.clone();
        Box::new(TestSocket { runtime, local })
    }

    async fn sleep(&self, duration: Duration) {
        let mut timer = self.new_timer(self.now() + duration);
        std::future::poll_fn(|cx| timer.poll(cx)).await;
    }
}

impl Runtime for TestRuntime {
    fn spawn(&self, task: Task) {
        self.world().spawned.push(task);
    }

    fn wrap_udp_socket(&self, _: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn new_timer(&self, deadline: Instant) -> Box<dyn AsyncTimer> {
        let mut world = self.world();
        let id = world.next_timer;
        world.next_timer += 1;
        let runtime = self.clone();
        Box::new(TestTimer {
            runtime,
            id,
            deadline,
        })
    }

    fn now(&self) -> Instant {
        self.world().now
    }
}

#[derive(Debug)]
struct TestSocket {
    runtime: TestRuntime,
    local: SocketAddr,
}

impl Drop for TestSocket {
    fn drop(&mut self) {
        self.runtime.world().mailboxes.remove(&self.local);
    }
}

impl AsyncUdpSocket for TestSocket {
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        packets: &mut Vec<Packet>,
    ) -> Poll<io::Result<()>> {
        let meanwhile = self.runtime.world().meanwhile.take();
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
        let mut world = self.runtime.world();
        if let Some(error) = world.error.take() {
            return Poll::Ready(Err(error.into()));
        }
        let now = world.now;
        let mailbox = world.mailboxes.get_mut(&self.local).unwrap();
        if mailbox.packets.front().is_some_and(|(at, _)| *at <= now) {
            packets.push(mailbox.packets.pop_front().unwrap().1);
            return Poll::Ready(Ok(()));
        }
        mailbox.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &Packet) -> Poll<io::Result<()>> {
        let mut world = self.runtime.world();
        world.attempts += 1;
        if world.attempts.is_multiple_of(5) {
            world.times_blocked += 1;
            let at = world.now + Duration::from_millis(1);
            world.blocked.push((at, cx.waker().clone()));
            return Poll::Pending;
        }
        let at = world.now + DELAY;
        let Some(mailbox) = world.mailboxes.get_mut(&packet.remote) else {
            return Poll::Ready(Err(io::ErrorKind::HostUnreachable.into()));
        };
        let packet = Packet::new(self.local, packet.contents.clone());
        mailbox.packets.push_back((at, packet));
        Poll::Ready(Ok(()))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }
}

#[derive(Debug)]
struct TestTimer {
    runtime: TestRuntime,
    id: u64,
    deadline: Instant,
}

impl AsyncTimer for TestTimer {
    fn reset(&mut self, deadline: Instant) {
        self.runtime.world().timers.remove(&self.id);
        self.deadline = deadline;
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut world = self.runtime.world();
        if self.deadline <= world.now {
            return Poll::Ready(());
        }
        let entry = (self.deadline, cx.waker().clone());
        world.timers.insert(self.id, entry);
        Poll::Pending
    }
}

/// The time between the two sides, and everything that they need.
fn start(
    options: &Options,
) -> (
    TestRuntime,
    UdpHandle<MoQServer<QuinnTransport>>,
    UdpHandle<MoQClient<QuinnTransport>>,
) {
    let Simulation {
        start,
        client,
        server,
        ..
    } = Simulation::new(options);
    let runtime = TestRuntime::new(start);
    let spawn = Arc::new(runtime.clone());
    let server = UdpHandle::spawn(spawn.clone(), runtime.socket(SERVER), server).unwrap();
    assert_eq!(server.local_addr(), SERVER.parse().unwrap());
    let client = UdpHandle::spawn(spawn, runtime.socket(CLIENT), client).unwrap();
    (runtime, server, client)
}

/// Answers one subscription with one large object.
async fn publish(mut server: UdpHandle<MoQServer<QuinnTransport>>) {
    loop {
        let UdpOutput::Event(event) = server.next().await.unwrap() else {
            panic!("data for the publisher");
        };
        let (session_id, event) = event.message;
        let request_id = match event {
            Event::Control {
                request_id,
                message: ControlMessage::Subscribe(_),
            } => request_id,
            // The handle is dropped, and the task has to end by itself.
            Event::Closed { .. } => return,
            _ => continue,
        };
        server.with(|server, now| {
            let message = ControlMessage::SubscribeOk(SubscribeOk::default());
            let command = Command::Control {
                request_id,
                message,
            };
            let command = Timed::new(now, (session_id, command));
            server.handle_event(command).unwrap();
            let data_stream_id = DataStreamId::new(0);
            let mut header = ObjectHeader::new(0, 0);
            header.subgroup = Some(0);
            for item in [
                TrackItem::BeginSubgroup {
                    data_stream_id,
                    group: 0,
                    subgroup: SubgroupIdFormat::Zero,
                    priority: None,
                    options: BeginSubgroupOptions::default(),
                },
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length: SIZE as u64,
                    at: now,
                },
                TrackItem::ObjectPayload {
                    data_stream_id,
                    payload: Bytes::from(vec![7; SIZE]),
                },
                TrackItem::EndOfSubgroup { data_stream_id },
            ] {
                let data = (session_id, TrackData::new(request_id, item));
                server.handle_write(Timed::new(now, data)).unwrap();
            }
        });
    }
}

fn wants_one() -> Command {
    let track = FullTrackName::new(TrackNamespace::new(["live"]), "one");
    Command::Control {
        request_id: RequestId::Local(0),
        message: ControlMessage::Subscribe(SubscribeRequest::new(track)),
    }
}

/// What is left of the object, and what came already.
async fn receive(client: &mut UdpHandle<MoQClient<QuinnTransport>>) {
    let mut received = 0;
    while received < SIZE {
        if let UdpOutput::Data(data) = client.next().await.unwrap()
            && let TrackItem::ObjectPayload { payload, .. } = data.message.item
        {
            received += payload.len();
        }
    }
}

async fn subscribe(
    mut client: UdpHandle<MoQClient<QuinnTransport>>,
    runtime: TestRuntime,
    took: Arc<Mutex<Option<Duration>>>,
) {
    let UdpOutput::Event(event) = client.next().await.unwrap() else {
        panic!("data without a subscription");
    };
    assert!(matches!(event.message, Event::Setup(_)));
    // Much longer than the connection lives if nobody cares for it.
    runtime.sleep(Duration::from_secs(100)).await;

    let start = runtime.now();
    client.with(|client, now| client.handle_event(Timed::new(now, wants_one())).unwrap());
    // A peer that is gone says nothing about the others.
    runtime.world().error = Some(io::ErrorKind::ConnectionReset);
    receive(&mut client).await;
    *took.lock().unwrap() = Some(runtime.now() - start);
    client.close().await.unwrap();
}

/// Everything ends, too: `run` waits for the tasks of both drivers.
#[rstest]
fn the_loop_runs_on_any_runtime(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let (runtime, server, client) = start(&Options::new(version));
    let took = Arc::new(Mutex::new(None));
    runtime.spawn(Box::pin(publish(server)));
    runtime.spawn(Box::pin(subscribe(client, runtime.clone(), took.clone())));
    runtime.run();

    // A few round trips, and nobody waits for a timer that does not come.
    let took = took.lock().unwrap().unwrap();
    assert!(
        took > 4 * DELAY && took < Duration::from_millis(500),
        "{took:?}"
    );
    assert!(runtime.world().times_blocked > 10);
}

#[test]
fn an_error_of_the_socket_reaches_the_application() {
    let (runtime, server, mut client) = start(&Options::new(Version::Draft22));
    let inner = runtime.clone();
    runtime.spawn(Box::pin(async move {
        client.next().await.unwrap();
        inner.world().error = Some(io::ErrorKind::PermissionDenied);
        client.with(|_, _| ()); // This wakes the driver.
        let error = client.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let error = client.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        assert!(client.close().await.is_err());
    }));
    drop(server);
    runtime.run();
}

/// As when a runtime shuts down.
#[test]
fn nobody_waits_for_a_driver_that_is_gone() {
    let (runtime, server, mut client) = start(&Options::new(Version::Draft22));
    let drivers = std::mem::take(&mut runtime.world().spawned);
    drop(drivers);
    runtime.spawn(Box::pin(async move {
        assert!(client.next().await.is_err());
        assert!(server.close().await.is_err());
    }));
    runtime.run();
}

#[test]
fn a_panic_of_the_application_does_not_end_the_connection() {
    let (runtime, server, client) = start(&Options::new(Version::Draft22));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.with(|_, _| panic!("a mistake of the application"));
    }));
    assert!(result.is_err());
    let took = Arc::new(Mutex::new(None));
    runtime.spawn(Box::pin(publish(server)));
    runtime.spawn(Box::pin(subscribe(client, runtime.clone(), took.clone())));
    runtime.run();
    assert!(took.lock().unwrap().is_some());
}

/// The application has a thread of its own. What it does while the driver is busy must
/// not wait for the next packet.
#[test]
fn a_command_in_the_middle_of_a_round_is_not_forgotten() {
    let (runtime, server, mut client) = start(&Options::new(Version::Draft22));
    let inner = runtime.clone();
    runtime.spawn(Box::pin(publish(server)));
    runtime.spawn(Box::pin(async move {
        client.next().await.unwrap();
        inner.sleep(Duration::from_secs(1)).await;
        let start = inner.now();
        let client = Arc::new(Mutex::new(Some(client)));
        let same = client.clone();
        inner.world().meanwhile = Some(Box::new(move || {
            let client = same.lock().unwrap();
            let command = |client: &mut MoQClient<_>, now| {
                client.handle_event(Timed::new(now, wants_one())).unwrap();
            };
            client.as_ref().unwrap().with(command);
        }));
        client.lock().unwrap().as_ref().unwrap().with(|_, _| ());
        while inner.world().meanwhile.is_some() {
            inner.sleep(Duration::from_millis(1)).await;
        }
        let mut client = client.lock().unwrap().take().unwrap();
        receive(&mut client).await;
        let took = inner.now() - start;
        assert!(took < Duration::from_millis(500), "{took:?}");
        client.close().await.unwrap();
    }));
    runtime.run();
}

/// A full session stops the peer. When the application reads again, the peer has to
/// know at once.
#[test]
fn reading_lets_the_peer_go_on() {
    let mut options = Options::new(Version::Draft22);
    options.client.buffering_thresholds.per_stream_receive = 20_000;
    options.client_transport = || {
        let mut config = moqt::transport::quinn::transport_config();
        config.stream_receive_window(30_000u32.into());
        config
    };
    let (runtime, server, mut client) = start(&options);
    let inner = runtime.clone();
    runtime.spawn(Box::pin(publish(server)));
    runtime.spawn(Box::pin(async move {
        client.next().await.unwrap();
        client.with(|client, now| client.handle_event(Timed::new(now, wants_one())).unwrap());
        inner.sleep(Duration::from_secs(5)).await;
        let start = inner.now();
        receive(&mut client).await;
        let took = inner.now() - start;
        assert!(took < Duration::from_millis(800), "{took:?}");
        client.close().await.unwrap();
    }));
    runtime.run();
}
