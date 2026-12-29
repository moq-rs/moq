//! `MoQClient` and `MoQServer` on a transport of our own, which does what the text of
//! a packet says. They know a transport only by its traits, so this needs no QUIC.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Instant;

use moqt::proto::{
    Command, Error, Event, MoQSettings, SessionCloseErrorCode, Setup, Timed, TransportAction,
    TransportInput, TransportType, Version,
};
use moqt::{
    AdapterEvent, Connection, ConnectionEvent, MoQClient, MoQServer, Packet, SessionId,
    TransportAdapter,
};
use rstest::rstest;
use sansio::Protocol;

#[derive(Debug, thiserror::Error)]
#[error("the cable is cut")]
struct CableIsCut;

/// The packet with this text cuts the cable.
const CUT: &str = "cut";
/// After this one, the next action finds it cut.
const CUT_LATER: &str = "cut later";
const CREDIT: &str = "credit";
const DRAINED: &str = "drained";

#[derive(Debug)]
struct TestConnection {
    remote: SocketAddr,
    events: VecDeque<ConnectionEvent<String>>,
    inputs: VecDeque<Timed<TransportInput>>,
    packets: VecDeque<Timed<Packet>>,
    is_cut: bool,
    is_drained: bool,
}

impl Protocol<Timed<String>, Timed<TransportAction>, ()> for TestConnection {
    type Rout = Timed<TransportInput>;
    type Wout = Timed<Packet>;
    type Eout = ConnectionEvent<String>;
    type Error = CableIsCut;
    type Time = Instant;

    fn handle_read(&mut self, input: Timed<String>) -> Result<(), CableIsCut> {
        match &input.message[..] {
            CUT => return Err(CableIsCut),
            CUT_LATER => self.is_cut = true,
            DRAINED => self.is_drained = true,
            _ => {}
        }
        let credit = TransportInput::UniStreamCredit { additional: 3 };
        self.inputs.push_back(Timed::new(input.now, credit));
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Timed<TransportInput>> {
        self.inputs.pop_front()
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) -> Result<(), CableIsCut> {
        if self.is_cut {
            return Err(CableIsCut);
        }
        let contents = format!("{:?}", action.message).into_bytes();
        let packet = Packet::new(self.remote, contents);
        self.packets.push_back(Timed::new(action.now, packet));
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        self.packets.pop_front()
    }

    fn poll_event(&mut self) -> Option<ConnectionEvent<String>> {
        self.events.pop_front()
    }

    fn close(&mut self, now: Instant) -> Result<(), CableIsCut> {
        let packet = Packet::new(self.remote, b"closed".to_vec());
        self.packets.push_back(Timed::new(now, packet));
        Ok(())
    }
}

impl Connection for TestConnection {
    type Input = String;
    type ToAdapter = String;

    fn transport_type(&self) -> TransportType {
        TransportType::Quic
    }

    fn version(&self) -> Option<Version> {
        Some(Version::Draft22)
    }

    fn supports_datagrams(&self) -> bool {
        true
    }

    fn error(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }

    fn is_drained(&self) -> bool {
        self.is_drained
    }
}

/// Every new address is a new connection.
#[derive(Debug, Default)]
struct TestAdapter {
    session_ids: BTreeMap<SocketAddr, SessionId>,
    packets: VecDeque<Timed<Packet>>,
    is_closed: bool,
}

impl TestAdapter {
    fn add(&mut self, remote: SocketAddr) -> (SessionId, TestConnection) {
        let session_id = SessionId::new(self.session_ids.len() as u64);
        self.session_ids.insert(remote, session_id);
        let connection = TestConnection {
            remote,
            events: [ConnectionEvent::Connected].into(),
            inputs: VecDeque::new(),
            packets: VecDeque::new(),
            is_cut: false,
            is_drained: false,
        };
        (session_id, connection)
    }
}

impl TransportAdapter for TestAdapter {
    type Connection = TestConnection;
    type Incoming = SocketAddr;
    type ConnectError = Infallible;

    fn connect(
        &mut self,
        _now: Instant,
        remote: SocketAddr,
        _server_name: &str,
    ) -> Result<(SessionId, TestConnection), Infallible> {
        Ok(self.add(remote))
    }

    fn handle_read(&mut self, packet: Timed<Packet>) -> Option<AdapterEvent<Self>> {
        let packet = packet.message;
        match self.session_ids.get(&packet.remote) {
            Some(&session_id) => {
                let text = String::from_utf8(packet.contents).unwrap();
                Some(AdapterEvent::Input(session_id, text))
            }
            None if self.is_closed => None,
            None => Some(AdapterEvent::Incoming(packet.remote)),
        }
    }

    fn accept(&mut self, _now: Instant, remote: SocketAddr) -> Option<(SessionId, TestConnection)> {
        Some(self.add(remote))
    }

    fn refuse(&mut self, now: Instant, remote: SocketAddr) {
        let packet = Packet::new(remote, b"refused".to_vec());
        self.packets.push_back(Timed::new(now, packet));
    }

    fn handle_event(&mut self, _session_id: SessionId, _event: String) -> Option<String> {
        None
    }

    fn poll_write(&mut self) -> Option<Timed<Packet>> {
        self.packets.pop_front()
    }

    fn close(&mut self) {
        self.is_closed = true;
    }
}

fn address(last: u8) -> SocketAddr {
    SocketAddr::from(([192, 0, 2, last], 4433))
}

fn packet(from: u8, text: &str) -> Timed<Packet> {
    let packet = Packet::new(address(from), text.as_bytes().to_vec());
    Timed::new(Instant::now(), packet)
}

fn client() -> MoQClient<TestAdapter> {
    let now = Instant::now();
    let (setup, settings) = (Setup::default(), MoQSettings::default());
    MoQClient::new(now, TestAdapter::default(), address(1), "", setup, settings).unwrap()
}

fn server() -> MoQServer<TestAdapter> {
    let now = Instant::now();
    let (setup, settings) = (Setup::default(), MoQSettings::default());
    MoQServer::new(now, TestAdapter::default(), setup, settings).unwrap()
}

#[test]
fn a_client_speaks_over_any_transport() {
    let mut client = client();
    client.handle_read(packet(1, CREDIT)).unwrap();
    let sent = std::iter::from_fn(|| client.poll_write());
    let sent: Vec<_> = sent
        .map(|packet| String::from_utf8(packet.message.contents).unwrap())
        .collect();
    assert!(sent[0].starts_with("CreateUniStream"), "{sent:?}");
    assert!(sent[1].starts_with("WriteStreamData"), "{sent:?}");
}

/// Before the session begins, in the middle of it, and when it wants to send.
#[rstest]
#[case(&[CUT])]
#[case(&[CREDIT, CUT])]
#[case(&[CREDIT, CUT, CUT])]
#[case(&[CUT_LATER])]
#[case(&[CUT_LATER, CUT])]
fn a_lost_connection_ends_the_session_once(#[case] packets: &[&str]) {
    let mut client = client();
    for text in packets {
        client.handle_read(packet(1, text)).unwrap();
    }
    let events: Vec<_> = std::iter::from_fn(|| client.poll_event()).collect();
    let [event] = &events[..] else {
        panic!("one end expected: {events:?}");
    };
    assert!(matches!(event.message, Event::Closed { .. }));
    client.handle_read(packet(1, CUT)).unwrap();
    client.handle_timeout(Instant::now()).unwrap();
    client.close(Instant::now()).unwrap();
    assert!(client.poll_event().is_none());
}

#[test]
fn a_client_may_give_up_before_the_session_begins() {
    let mut client = client();
    client.close(Instant::now()).unwrap();
    let event = client.poll_event().unwrap().message;
    let code = SessionCloseErrorCode::NO_ERROR;
    let by_peer = false;
    assert_eq!(event, Event::Closed { code, by_peer });
    assert!(client.poll_event().is_none());
    assert!(client.session().is_none());
    let packet = client.poll_write().unwrap().message;
    assert_eq!(packet.contents, b"closed");
}

#[test]
fn a_server_keeps_its_connections_apart() {
    let mut server = server();
    for from in [1, 2] {
        server.handle_read(packet(from, "hello")).unwrap();
        server.handle_read(packet(from, CREDIT)).unwrap();
    }
    server.handle_read(packet(1, CUT)).unwrap();
    let (session_id, event) = server.poll_event().unwrap().message;
    assert_eq!(session_id, SessionId::new(0));
    assert!(matches!(event, Event::Closed { .. }));
    assert!(server.poll_event().is_none());
    assert!(server.connection(SessionId::new(1)).is_some());
    assert_eq!(
        server.session_ids().collect::<Vec<_>>(),
        [SessionId::new(1)]
    );
    assert!(server.session(SessionId::new(1)).is_some());

    // It is forgotten when the transport needs it no more either.
    server.handle_read(packet(1, DRAINED)).unwrap();
    assert!(server.connection(SessionId::new(0)).is_none());
    // A late packet for it does no harm.
    server.handle_read(packet(1, CREDIT)).unwrap();
}

#[test]
fn a_closed_server_takes_nobody_new() {
    let mut server = server();
    server.handle_read(packet(1, "hello")).unwrap();
    server.close(Instant::now()).unwrap();
    server.handle_read(packet(2, "hello")).unwrap();
    assert!(server.connection(SessionId::new(0)).is_some());
    assert!(server.connection(SessionId::new(1)).is_none());
}

#[test]
fn a_full_server_refuses_the_next_one() {
    let mut server = server();
    server.set_max_connections(1);
    server.handle_read(packet(1, "hello")).unwrap();
    server.handle_read(packet(2, "hello")).unwrap();
    assert!(server.connection(SessionId::new(1)).is_none());
    let packet = server.poll_write().unwrap().message;
    assert_eq!(
        (packet.remote, &packet.contents[..]),
        (address(2), &b"refused"[..])
    );
}

/// A client is no server.
#[test]
fn a_client_refuses_connections() {
    let mut client = client();
    client.handle_read(packet(2, "hello")).unwrap();
    let packet = client.poll_write().unwrap().message;
    assert_eq!(
        (packet.remote, &packet.contents[..]),
        (address(2), &b"refused"[..])
    );
}

#[test]
fn a_command_for_a_session_that_is_not_there() {
    let mut server = server();
    let command = (SessionId::new(7), Command::Drain);
    let result = server.handle_event(Timed::new(Instant::now(), command));
    assert!(matches!(result, Err(Error::Closed)));
}
