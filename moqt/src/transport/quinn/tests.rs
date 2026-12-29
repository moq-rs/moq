//! `SansIoConnection` on both ends, without a runtime.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput, Version,
};
use quinn_proto::{ClientConfig, ConnectionHandle, DatagramEvent, Endpoint, ServerConfig};
use rustls::pki_types::PrivatePkcs8KeyDer;

use super::sans_io::SansIoConnection;
use super::{client_config, server_config, transport_config};
use crate::Packet;

fn address(last: u8) -> SocketAddr {
    SocketAddr::from(([192, 0, 2, last], 4433))
}

struct Side {
    endpoint: Endpoint,
    address: SocketAddr,
    connection: Option<(ConnectionHandle, SansIoConnection)>,
    inputs: Vec<TransportInput>,
}

impl Side {
    fn new(endpoint: Endpoint, address: SocketAddr) -> Self {
        Self {
            endpoint,
            address,
            connection: None,
            inputs: Vec::new(),
        }
    }

    fn action(&mut self, now: Instant, action: TransportAction) {
        let (_, connection) = self.connection.as_mut().unwrap();
        connection.handle_action(Timed::new(now, action));
    }

    fn receive(&mut self, now: Instant, packet: Packet) {
        let data = BytesMut::from(&packet.contents[..]);
        let mut buffer = Vec::new();
        let event = self
            .endpoint
            .handle(now, packet.remote, None, None, data, &mut buffer);
        match event {
            Some(DatagramEvent::NewConnection(incoming)) => {
                let accepted = self.endpoint.accept(incoming, now, &mut buffer, None);
                let (handle, connection) = accepted.unwrap();
                self.connection = Some((handle, SansIoConnection::new(now, connection)));
            }
            Some(DatagramEvent::ConnectionEvent(_, event)) => {
                let (_, connection) = self.connection.as_mut().unwrap();
                connection.handle_event(now, event);
            }
            Some(DatagramEvent::Response(_)) | None => {}
        }
    }

    /// What it sends now.
    fn send(&mut self, now: Instant) -> Vec<Packet> {
        let Some((handle, connection)) = &mut self.connection else {
            return Vec::new();
        };
        while let Some(event) = connection.poll_endpoint_event() {
            if let Some(answer) = self.endpoint.handle_event(*handle, event) {
                connection.handle_event(now, answer);
            }
        }
        let inputs = std::iter::from_fn(|| connection.poll_input());
        self.inputs.extend(inputs.map(|input| input.message));
        let packets = std::iter::from_fn(|| connection.poll_packet());
        let packets = packets.map(|packet| Packet {
            remote: self.address,
            ..packet
        });
        packets.collect()
    }
}

/// Until neither has anything to say.
fn run(now: Instant, sides: &mut [Side; 2]) {
    loop {
        let packets = sides.each_mut().map(|side| side.send(now));
        if packets.iter().all(Vec::is_empty) {
            return;
        }
        let [a, b] = packets;
        let [first, second] = &mut *sides;
        a.into_iter().for_each(|packet| second.receive(now, packet));
        b.into_iter().for_each(|packet| first.receive(now, packet));
    }
}

/// For a client and a server that know each other.
pub(super) fn configs() -> (ClientConfig, ServerConfig) {
    let made = rcgen::generate_simple_self_signed(["relay.test".to_owned()]).unwrap();
    let certificate = made.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());

    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate.clone()).unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let client = client_config(tls, Version::ALL, transport_config()).unwrap();

    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key.into())
        .unwrap();
    let server = server_config(tls, Version::ALL, transport_config()).unwrap();
    (client, server)
}

/// The client is the first one.
fn connected(now: Instant) -> [Side; 2] {
    let (client_quic, server_quic) = configs();
    let endpoint = Endpoint::new(Arc::default(), None, false, None);
    let mut client = Side::new(endpoint, address(1));
    let (handle, connection) = client
        .endpoint
        .connect(now, client_quic, address(2), "relay.test")
        .unwrap();
    client.connection = Some((handle, SansIoConnection::new(now, connection)));

    let endpoint = Endpoint::new(Arc::default(), Some(Arc::new(server_quic)), false, None);
    let mut sides = [client, Side::new(endpoint, address(2))];
    run(now, &mut sides);
    sides
}

/// From the client. What each side calls it.
fn open_stream(now: Instant, sides: &mut [Side; 2]) -> (StreamId, StreamId) {
    let ours = StreamId::Local(0);
    let priority = SendPriority::Request;
    let create = TransportAction::CreateBidiStream {
        stream_id: ours,
        priority,
    };
    sides[0].action(now, create);
    let write = TransportAction::WriteStreamData {
        stream_id: ours,
        data: Bytes::from_static(b"hello"),
        fin: false,
    };
    sides[0].action(now, write);
    run(now, sides);
    let inputs = std::mem::take(&mut sides[1].inputs);
    let new = inputs.iter().find_map(|input| match input {
        TransportInput::NewBidiStream { stream_id } => Some(*stream_id),
        _ => None,
    });
    (ours, new.unwrap())
}

/// In both directions of one stream, with the code.
#[test]
fn stop_sending_and_reset_reach_the_peer() {
    let now = Instant::now();
    let mut sides = connected(now);
    let (ours, theirs) = open_stream(now, &mut sides);
    sides[0].inputs.clear();
    let stop = |stream_id, code| TransportAction::StopSending {
        stream_id,
        code: ResetStreamErrorCode::new(code),
    };
    sides[1].action(now, stop(theirs, 0x42));
    run(now, &mut sides);
    let stopped = TransportInput::StopSending {
        stream_id: ours,
        code: ResetStreamErrorCode::new(0x42),
    };
    assert_eq!(sides[0].inputs, [stopped]);

    sides[1].inputs.clear();
    let reset = TransportAction::ResetStream {
        stream_id: theirs,
        code: ResetStreamErrorCode::new(0x43),
    };
    sides[0].inputs.clear();
    sides[1].action(now, reset);
    run(now, &mut sides);
    let reset = TransportInput::ResetStream {
        stream_id: ours,
        code: ResetStreamErrorCode::new(0x43),
    };
    assert_eq!(sides[0].inputs, [reset]);
}

/// The session acts before it hears that the peer has ended a stream.
#[test]
fn late_actions_do_no_harm() {
    let now = Instant::now();
    let mut sides = connected(now);
    let (ours, theirs) = open_stream(now, &mut sides);
    let code = ResetStreamErrorCode::new(1);
    let stop = |stream_id| TransportAction::StopSending { stream_id, code };
    let reset = |stream_id| TransportAction::ResetStream { stream_id, code };
    let write = |stream_id| TransportAction::WriteStreamData {
        stream_id,
        data: Bytes::from_static(b"more"),
        fin: true,
    };
    sides[1].action(now, stop(theirs));
    sides[1].action(now, reset(theirs));
    run(now, &mut sides);
    sides[1].inputs.clear();
    // Nobody wants this any more, and it does not arrive.
    sides[0].action(now, write(ours));
    run(now, &mut sides);
    for _ in 0..2 {
        sides[0].action(now, stop(ours));
        sides[0].action(now, reset(ours));
        sides[1].action(now, write(theirs));
        sides[1].action(now, reset(theirs));
    }
    run(now, &mut sides);
    let is_data = |input: &TransportInput| matches!(input, TransportInput::StreamData { .. });
    assert!(!sides[1].inputs.iter().any(is_data));
    for side in &sides {
        assert!(!side.connection.as_ref().unwrap().1.has_streams());
    }

    // The connection still works, until it is closed.
    let close = TransportAction::CloseSession {
        code: SessionCloseErrorCode::new(0x44),
        reason: "enough".to_owned(),
    };
    sides[0].action(now, close);
    sides[0].action(now, write(ours));
    sides[1].inputs.clear();
    run(now, &mut sides);
    let code = Some(SessionCloseErrorCode::new(0x44));
    assert_eq!(sides[1].inputs, [TransportInput::SessionEnd { code }]);
}
