//! The task of the transport with a socket that takes packets only when the test says so.

use std::pin::pin;

use moqp::{SessionCloseErrorCode, Timed, TransportAction};

use super::super::tests::configs;
use super::*;
use crate::testing::{StillRuntime, Wakes};

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1);

#[derive(Debug, Default)]
struct Wire {
    is_open: bool,
    sent: usize,
    waker: Option<Waker>,
}

#[derive(Debug, Clone, Default)]
struct TestSocket(Arc<Mutex<Wire>>);

impl TestSocket {
    fn open(&self) {
        let mut wire = self.0.lock().unwrap();
        wire.is_open = true;
        wire.waker.take().unwrap().wake();
    }

    fn sent(&self) -> usize {
        self.0.lock().unwrap().sent
    }
}

impl AsyncUdpSocket for TestSocket {
    fn poll_recv(&mut self, _: &mut Context<'_>, _: &mut Vec<Packet>) -> Poll<io::Result<()>> {
        Poll::Pending
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, _: &Packet) -> Poll<io::Result<()>> {
        let mut wire = self.0.lock().unwrap();
        if !wire.is_open {
            wire.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        wire.sent += 1;
        Poll::Ready(Ok(()))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(LOCAL)
    }
}

struct Test {
    socket: TestSocket,
    transport: QuinnTransport,
    task: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    wakes: Arc<Wakes>,
}

impl Test {
    fn new() -> Self {
        let (runtime, socket) = (StillRuntime::new(), TestSocket::default());
        let (client, server) = configs();
        let endpoint = Endpoint::new(Arc::default(), Some(Arc::new(server)), false, None);
        let boxed = Box::new(socket.clone());
        let transport = QuinnTransport::new(runtime.clone(), boxed, endpoint, Some(client));
        let mut test = Self {
            socket,
            transport: transport.unwrap(),
            task: Some(runtime.take_task()),
            wakes: Arc::default(),
        };
        test.poll_task();
        test
    }

    fn poll_task(&mut self) {
        let task = self.task.as_mut().unwrap();
        assert!(self.wakes.poll(task.as_mut()).is_pending());
    }

    /// Only as long as somebody wakes it.
    fn run_task(&mut self) {
        while self.wakes.take() > 0 {
            self.poll_task();
        }
    }

    /// Until there is no room any more.
    fn fill(&self) -> u64 {
        let packet = Packet::new(LOCAL, vec![0; 100]);
        self.transport.shared.send(vec![packet; MAX_TO_SEND])
    }
}

#[test]
fn who_waits_for_the_socket_goes_on_when_it_does() {
    let mut test = Test::new();
    let shared = test.transport.shared.clone();
    let queued = test.fill();
    let (room, sent) = (Arc::new(Wakes::default()), Arc::new(Wakes::default()));
    assert_eq!(room.with(|cx| shared.poll_room(cx)), 0);
    test.run_task();
    assert!(sent.with(|cx| shared.poll_sent(cx, queued)).is_pending());
    assert_eq!((room.take(), test.socket.sent()), (0, 0));

    test.socket.open();
    test.run_task();
    assert_eq!(test.socket.sent(), MAX_TO_SEND);
    assert!(room.take() > 0 && sent.take() > 0);
    assert_eq!(room.with(|cx| shared.poll_room(cx)), BATCH);
    assert!(sent.with(|cx| shared.poll_sent(cx, queued)).is_ready());
}

#[test]
fn nobody_waits_for_a_socket_that_is_gone() {
    let mut test = Test::new();
    let shared = test.transport.shared.clone();
    let queued = test.fill();
    let wakes = Arc::new(Wakes::default());
    assert!(wakes.with(|cx| shared.poll_sent(cx, queued)).is_pending());
    test.task = None;
    assert!(wakes.take() > 0);
    assert!(wakes.with(|cx| shared.poll_sent(cx, queued)).is_ready());
}

/// The peer has not been told as long as the packet that says so has no room.
#[test]
fn the_last_packet_waits_for_room() {
    let mut test = Test::new();
    let mut connection = test.transport.open(LOCAL, "relay.test").unwrap();
    let wakes = Arc::new(Wakes::default());
    assert!(wakes.with(|cx| connection.poll_connected(cx)).is_pending());
    test.socket.0.lock().unwrap().is_open = true;
    test.run_task();
    let hello = test.socket.sent();
    assert!(hello > 0);

    test.socket.0.lock().unwrap().is_open = false;
    test.fill();
    let close = TransportAction::CloseSession {
        code: SessionCloseErrorCode::NO_ERROR,
        reason: String::new(),
    };
    let now = test.transport.shared.runtime.now();
    connection.handle_write(Timed::new(now, close));
    assert!(wakes.with(|cx| connection.poll_closed(cx)).is_pending());
    test.run_task();
    wakes.take();
    test.socket.open();
    test.run_task();
    assert!(wakes.take() > 0);
    // Now it has a place, but it has not gone yet.
    assert!(wakes.with(|cx| connection.poll_closed(cx)).is_pending());
    test.run_task();
    assert!(wakes.take() > 0);
    assert!(wakes.with(|cx| connection.poll_closed(cx)).is_ready());
    assert_eq!(test.socket.sent(), hello + MAX_TO_SEND + 1);
}

/// Its session does nothing, but the peer goes on and on.
#[test]
fn a_connection_that_is_too_slow_loses_packets() {
    let test = Test::new();
    let shared = test.transport.shared.clone();
    let now = shared.runtime.now();
    let (config, _) = configs();
    let mut client = Endpoint::new(Arc::default(), None, false, None);
    let (_, connection) = client.connect(now, config, LOCAL, "relay.test").unwrap();
    let hello = SansIoConnection::new(now, connection)
        .poll_packet()
        .unwrap();
    shared.state.with(|state| state.receive(now, hello.clone()));
    let mut accept = pin!(test.transport.accept());
    let Poll::Ready(Some(_connection)) = test.wakes.poll(accept.as_mut()) else {
        panic!("a client has come");
    };
    shared.state.with(|state| {
        for _ in 0..2 * MAX_RECEIVED {
            state.receive(now, hello.clone());
        }
        let entry = state.connections.values().next().unwrap();
        let Owner::Session(mailbox) = &entry.owner else {
            panic!("{entry:?}");
        };
        assert_eq!(mailbox.lock().events.len(), MAX_RECEIVED);
    });
}
