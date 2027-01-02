use std::collections::HashMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::Timed;
use moqp::Version::{self, Draft18, Draft22};
use moqp::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use moqp::transport::{SendPriority, StreamId, TransportAction, TransportInput, TransportType};
use rstest::rstest;
use sansio::Protocol;

use crate::transport::Connected;
use crate::transport::web_transport::WebTransportError;
use crate::transport::web_transport::http3::{
    self, CONTROL, FAREWELL, HANDSHAKE, Http3, NO_ERROR, REQUEST, REST, SHORT_FAREWELL, Side,
    State, close_capsule, code, request, to_http3,
};
use crate::transport::web_transport::messages::{self, PeerSettings, Request, Response};

const URI: &str = "moqt://relay.test:4433/x?y";

/// One side, on a QUIC that never loses anything.
struct End {
    http3: Http3,
    now: Instant,
    /// The least important bits of its streams in QUIC.
    is_server: u64,
    /// The numbers in QUIC of the streams that it has opened.
    opened: HashMap<StreamId, u64>,
    counts: [u64; 2],
    /// What QUIC was told to do, for tests that have no other side.
    done: Vec<TransportAction>,
}

impl End {
    fn new(side: Side) -> Self {
        let now = Instant::now();
        let is_server = u64::from(matches!(side, Side::Server(_)));
        Self {
            http3: Http3::new(now, side, true),
            now,
            is_server,
            opened: HashMap::new(),
            counts: [0; 2],
            done: Vec::new(),
        }
    }

    fn client(versions: &[Version]) -> Self {
        let request = request(&URI.parse().unwrap(), versions).unwrap();
        Self::new(Side::Client(request, versions.to_vec()))
    }

    fn server(versions: &[Version]) -> Self {
        Self::new(Side::Server(versions.to_vec()))
    }

    /// QUIC allows it some streams.
    fn with_credit(mut self) -> Self {
        self.read(TransportInput::UniStreamCredit { additional: 5 });
        self.read(TransportInput::BidiStreamCredit { additional: 5 });
        self.read(TransportInput::MaxDatagramSize(Some(1200)));
        self
    }

    fn read(&mut self, input: TransportInput) {
        let Ok(()) = self.http3.handle_read(Timed::new(self.now, input));
    }

    fn write(&mut self, action: TransportAction) {
        let Ok(()) = self.http3.handle_write(Timed::new(self.now, action));
    }

    fn wait(&mut self, time: Duration) {
        self.now += time;
        let Ok(()) = self.http3.handle_timeout(self.now);
    }

    fn event(&mut self) -> Option<Result<Connected, WebTransportError>> {
        self.http3.poll_event()
    }

    fn inputs(&mut self) -> Vec<TransportInput> {
        std::iter::from_fn(|| self.http3.poll_read()).collect()
    }

    /// Without what every session gets at first.
    fn news(&mut self) -> Vec<TransportInput> {
        let mut inputs = self.inputs();
        inputs.retain(|input| {
            !matches!(
                input,
                TransportInput::UniStreamCredit { .. }
                    | TransportInput::BidiStreamCredit { .. }
                    | TransportInput::MaxDatagramSize(_)
            )
        });
        inputs
    }

    fn actions(&mut self) -> Vec<TransportAction> {
        std::iter::from_fn(|| self.http3.poll_write()).collect()
    }

    fn open(&mut self, stream_id: StreamId, is_uni: bool) -> u64 {
        let count = &mut self.counts[usize::from(is_uni)];
        let id = *count * 4 + u64::from(is_uni) * 2 + self.is_server;
        *count += 1;
        self.opened.insert(stream_id, id);
        id
    }

    /// As the peer knows it.
    fn in_quic(&self, stream_id: StreamId) -> StreamId {
        match stream_id {
            StreamId::Local(_) => StreamId::Peer(self.opened[&stream_id]),
            StreamId::Peer(id) => stream_id_of(id, self.is_server == 0),
            _ => unreachable!(),
        }
    }

    /// Data of a stream that the peer has opened, in pieces of this size.
    fn feed(&mut self, id: u64, data: &[u8], size: usize) {
        let stream_id = StreamId::Peer(id);
        self.read(if id & 2 != 0 {
            TransportInput::NewUniStream { stream_id }
        } else {
            TransportInput::NewBidiStream { stream_id }
        });
        self.go_on(id, data, size);
    }

    fn go_on(&mut self, id: u64, data: &[u8], size: usize) {
        for piece in data.chunks(size) {
            self.read(data_of(StreamId::Peer(id), piece, false));
        }
    }

    /// The error code of QUIC if it was closed.
    fn closed(&mut self) -> Option<u64> {
        let actions = self.actions();
        self.done.extend(actions);
        self.done.iter().find_map(|action| match action {
            TransportAction::CloseSession { code, .. } => Some(code.0),
            _ => None,
        })
    }
}

/// The peer has opened it, and hears of it again.
fn stream_id_of(id: u64, is_client: bool) -> StreamId {
    // Only the request goes both ways in these tests.
    assert_eq!((id, is_client), (0, false));
    REQUEST
}

fn data_of(stream_id: StreamId, data: &[u8], fin: bool) -> TransportInput {
    TransportInput::StreamData {
        stream_id,
        data: Bytes::copy_from_slice(data),
        fin,
    }
}

/// QUIC between the two, until both are silent. Stream data comes in pieces of this size.
fn carry(client: &mut End, server: &mut End, size: usize) {
    loop {
        let has_moved = [one_way(client, server, size), one_way(server, client, size)];
        if has_moved == [false, false] {
            return;
        }
    }
}

fn one_way(from: &mut End, to: &mut End, size: usize) -> bool {
    let actions = from.actions();
    let has_moved = !actions.is_empty();
    for action in actions {
        match action {
            TransportAction::CreateUniStream { stream_id, .. } => {
                let stream_id = StreamId::Peer(from.open(stream_id, true));
                to.read(TransportInput::NewUniStream { stream_id });
            }
            TransportAction::CreateBidiStream { stream_id, .. } => {
                let stream_id = StreamId::Peer(from.open(stream_id, false));
                to.read(TransportInput::NewBidiStream { stream_id });
            }
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                let stream_id = from.in_quic(stream_id);
                for piece in data.chunks(size) {
                    to.read(data_of(stream_id, piece, false));
                }
                if fin {
                    to.read(data_of(stream_id, b"", true));
                }
            }
            TransportAction::ResetStream { stream_id, code } => {
                let stream_id = from.in_quic(stream_id);
                to.read(TransportInput::ResetStream { stream_id, code });
            }
            TransportAction::SendDatagram(data) => to.read(TransportInput::Datagram(data)),
            TransportAction::CloseSession { code, .. } => {
                to.read(TransportInput::SessionEnd { code: Some(code) });
            }
            action => from.done.push(action),
        }
    }
    has_moved
}

fn open(size: usize) -> (End, End) {
    let mut client = End::client(&[Draft18, Draft22]).with_credit();
    let mut server = End::server(&[Draft22, Draft18]).with_credit();
    carry(&mut client, &mut server, size);
    for (end, uri) in [(&mut client, None), (&mut server, Some(URI))] {
        let connected = end.event().unwrap().unwrap();
        assert_eq!(connected.version, Some(Draft22)); // The first one of the server.
        assert_eq!(connected.transport_type, TransportType::WebTransport);
        assert_eq!(connected.uri.map(|uri| uri.to_string()).as_deref(), uri);
        assert_eq!(end.http3.poll_timeout(), None);
    }
    (client, server)
}

fn data(kind: SendPriority, stream_id: StreamId, is_uni: bool) -> TransportAction {
    let priority = kind;
    if is_uni {
        TransportAction::CreateUniStream {
            stream_id,
            priority,
        }
    } else {
        TransportAction::CreateBidiStream {
            stream_id,
            priority,
        }
    }
}

fn write(stream_id: StreamId, data: &'static [u8], fin: bool) -> TransportAction {
    TransportAction::WriteStreamData {
        stream_id,
        data: Bytes::from_static(data),
        fin,
    }
}

fn settings() -> Vec<u8> {
    messages::control_stream()
}

fn request_of(protocols: &[&str]) -> Vec<u8> {
    let request = Request {
        authority: "relay.test".to_owned(),
        path: "/".to_owned(),
        protocols: protocols.iter().map(ToString::to_string).collect(),
    };
    request.encode(PeerSettings {
        has_web_transport: true,
        is_new: true,
    })
}

// --- The handshake

#[rstest]
fn both_sides_agree(#[values(1, 2, 7, 10_000)] size: usize) {
    let (mut client, mut server) = open(size);
    // HTTP/3 has taken one of 5 uni streams, and the request one bidi stream of the client.
    let first = |bidi| {
        [
            TransportInput::MaxDatagramSize(Some(1199)),
            TransportInput::UniStreamCredit { additional: 4 },
            TransportInput::BidiStreamCredit { additional: bidi },
        ]
    };
    assert_eq!(client.inputs(), first(4));
    assert_eq!(server.inputs(), first(5));
}

/// QUIC may allow the first streams only later.
#[test]
fn it_waits_for_credit() {
    let mut client = End::client(Version::ALL);
    client.feed(3, &settings(), 100);
    assert_eq!(client.actions(), []);
    client.read(TransportInput::BidiStreamCredit { additional: 1 });
    assert_eq!(client.actions().len(), 2);
    client.read(TransportInput::UniStreamCredit { additional: 1 });
    assert_eq!(client.actions().len(), 2);
}

#[rstest]
#[case(&[Draft18], &[Draft22, Draft18], Some(Draft18))]
#[case(&[Draft22, Draft18], &[Draft18, Draft22], Some(Draft18))]
#[case(&[Draft18], &[Draft22], None)]
#[case(&[], &[Draft22], None)]
fn the_first_version_of_the_server_wins(
    #[case] offered: &[Version],
    #[case] known: &[Version],
    #[case] chosen: Option<Version>,
) {
    let mut client = End::client(offered).with_credit();
    let mut server = End::server(known).with_credit();
    carry(&mut client, &mut server, 50);
    let (client_event, server_event) = (client.event().unwrap(), server.event().unwrap());
    if chosen.is_some() {
        assert_eq!(client_event.unwrap().version, chosen);
        assert_eq!(server_event.unwrap().version, chosen);
    } else {
        let status = 400;
        assert_eq!(client_event, Err(WebTransportError::Rejected { status }));
        assert_eq!(server_event, Err(WebTransportError::NoCommonVersion));
        // The client has read it, so the server does not wait.
        assert!(client.http3.is_over() && server.http3.is_over());
    }
}

/// It gives its answer before QUIC ends, and does not wait for ever.
#[test]
fn a_client_that_ignores_its_refusal() {
    let mut server = End::server(Version::ALL).with_credit();
    server.feed(2, &settings(), 100);
    server.feed(0, &request_of(&["moqt-17"]), 100);
    assert_eq!(
        server.event(),
        Some(Err(WebTransportError::NoCommonVersion))
    );
    assert_eq!(server.closed(), None);
    server.wait(FAREWELL);
    assert_eq!(server.closed(), Some(NO_ERROR));
    assert!(server.http3.is_over());
}

/// Any other request, or something that is none.
#[test]
fn a_request_for_something_else() {
    let mut server = End::server(Version::ALL).with_credit();
    server.feed(2, &settings(), 100);
    // An empty HEADERS frame, but for the prefix of the compression.
    server.feed(0, b"\x01\x02\x00\x00", 100);
    let error = server.event().unwrap().unwrap_err();
    assert!(
        matches!(error, WebTransportError::WrongRequest { .. }),
        "{error}"
    );
    // Headers that need a table which we do not have. That is a mistake of HTTP/3.
    let mut server = End::server(Version::ALL).with_credit();
    server.feed(2, &settings(), 100);
    server.feed(0, b"\x01\x03\x02\x00\x80", 100);
    assert_eq!(server.closed(), Some(code::QPACK_DECOMPRESSION_FAILED));
    // The second request on a connection. Only the first can be a session.
    let (mut client, mut server) = open(100);
    server.feed(4, &request_of(&["moqt-22"]), 100);
    let code = ResetStreamErrorCode::new(code::REQUEST_REJECTED);
    let stream_id = StreamId::Peer(4);
    assert_eq!(
        server.actions(),
        [
            TransportAction::ResetStream { stream_id, code },
            TransportAction::StopSending { stream_id, code },
        ]
    );
    assert_eq!((server.news(), client.news()), (vec![], vec![]));
}

#[test]
fn a_peer_without_web_transport() {
    let mut client = End::client(Version::ALL).with_credit();
    // Only MAX_FIELD_SECTION_SIZE.
    client.feed(3, b"\x00\x04\x02\x06\x20", 1);
    assert_eq!(client.event(), Some(Err(WebTransportError::NotSupported)));
    assert_eq!(client.closed(), Some(NO_ERROR));
}

#[test]
fn a_peer_that_never_answers() {
    for mut end in [End::client(Version::ALL), End::server(Version::ALL)] {
        end.wait(HANDSHAKE - Duration::from_millis(1));
        assert_eq!(end.event(), None);
        end.wait(Duration::from_millis(1));
        assert_eq!(end.event(), Some(Err(WebTransportError::TimedOut)));
        assert_eq!(end.closed(), Some(NO_ERROR));
    }
}

/// A server may choose a version that nobody has asked for, or none.
#[rstest]
#[case(Some("moqt-18"))]
#[case(Some("something"))]
#[case(None)]
fn a_server_that_chooses_something_else(#[case] protocol: Option<&str>) {
    let mut client = End::client(&[Draft22]).with_credit();
    client.feed(3, &settings(), 100);
    // There may be answers before the last one.
    let answer = |status, protocol: Option<&str>| {
        let protocol = protocol.map(ToOwned::to_owned);
        Response { status, protocol }.encode()
    };
    let data = [answer(103, None), answer(200, protocol)].concat();
    client.read(data_of(REQUEST, &data, false));
    assert_eq!(client.event().unwrap().unwrap().version, None);
}

// --- Streams and datagrams

#[rstest]
fn streams_have_a_header(#[values(1, 3, 4, 10_000)] size: usize, #[values(true, false)] big: bool) {
    static BIG: [u8; 5000] = [7; 5000];
    let first = if big { &BIG[..] } else { b"ab" };
    let (mut client, mut server) = open(size);
    for (number, is_uni) in [(0, true), (1, false)] {
        let stream_id = StreamId::Local(number);
        client.write(data(SendPriority::Control, stream_id, is_uni));
        // As long as there is no data, the peer does not hear of it.
        client.write(write(stream_id, b"", false));
        carry(&mut client, &mut server, size);
        assert_eq!(server.news(), []);
        client.write(write(stream_id, first, false));
        client.write(write(stream_id, b"c", true));
        carry(&mut client, &mut server, size);

        let mut news = server.news().into_iter();
        // The request is stream 0, and the control stream of HTTP/3 is stream 2.
        let peer = StreamId::Peer(if is_uni { 6 } else { 4 });
        assert_eq!(
            news.next(),
            Some(if is_uni {
                TransportInput::NewUniStream { stream_id: peer }
            } else {
                TransportInput::NewBidiStream { stream_id: peer }
            })
        );
        let (mut all, mut has_ended) = (Vec::new(), false);
        for input in news {
            let TransportInput::StreamData {
                stream_id,
                data,
                fin,
            } = input
            else {
                panic!("{input:?}");
            };
            assert_eq!((stream_id, has_ended), (peer, false));
            all.extend_from_slice(&data);
            has_ended = fin;
        }
        assert_eq!(all, [first, b"c"].concat());
        assert!(has_ended);

        // The header does not count.
        let total = all.len() as u64;
        client.read(TransportInput::Written {
            stream_id,
            total: 3,
        });
        client.read(TransportInput::Written {
            stream_id,
            total: total + 3,
        });
        client.read(TransportInput::Finished { stream_id });
        assert_eq!(
            client.news(),
            [
                TransportInput::Written { stream_id, total },
                TransportInput::Finished { stream_id }
            ]
        );
    }
    assert!(client.http3.unsent.is_empty());
}

/// On a stream that the peer has opened, there is no header in the other direction.
#[test]
fn the_other_half_has_no_header() {
    let (_, mut server) = open(100);
    server.feed(4, b"\x40\x41\x00abc", 100);
    server.news();
    let stream_id = StreamId::Peer(4);
    server.write(write(stream_id, b"def", false));
    assert_eq!(server.actions(), [write(stream_id, b"def", false)]);
    let total = 3;
    server.read(TransportInput::Written { stream_id, total });
    assert_eq!(
        server.news(),
        [TransportInput::Written { stream_id, total }]
    );
}

#[test]
fn codes_are_translated() {
    let (mut client, _) = open(100);
    let stream_id = StreamId::Local(0);
    let code = |code| ResetStreamErrorCode::new(code);
    client.write(TransportAction::ResetStream {
        stream_id,
        code: code(5),
    });
    client.write(TransportAction::StopSending {
        stream_id,
        code: code(30),
    });
    // There is one code of 31 that WebTransport leaves out.
    let first = 0x52e4_a40f_a8db;
    assert_eq!(
        client.actions(),
        [
            TransportAction::ResetStream {
                stream_id,
                code: code(first + 5)
            },
            TransportAction::StopSending {
                stream_id,
                code: code(first + 31)
            },
        ]
    );
    for (on_the_way, told) in [
        (code(first + 5), code(5)),
        (code(first + 31), code(30)),
        (code(0x10c), ResetStreamErrorCode::INTERNAL_ERROR),
    ] {
        let code = on_the_way;
        client.read(TransportInput::ResetStream { stream_id, code });
        client.read(TransportInput::StopSending { stream_id, code });
        let code = told;
        assert_eq!(
            client.news(),
            [
                TransportInput::ResetStream { stream_id, code },
                TransportInput::StopSending { stream_id, code }
            ]
        );
    }
}

/// The peer stops our half of a stream before we know what the stream is for.
#[test]
fn a_stop_that_comes_too_early() {
    let (_, mut server) = open(100);
    let stream_id = StreamId::Peer(4);
    server.feed(4, b"\x40", 1);
    let code = to_http3(ResetStreamErrorCode::new(1));
    server.read(TransportInput::StopSending { stream_id, code });
    assert_eq!(server.news(), []);
    server.go_on(4, b"\x41\x00", 1);
    let code = ResetStreamErrorCode::new(1);
    assert_eq!(
        server.news(),
        [
            TransportInput::NewBidiStream { stream_id },
            TransportInput::StopSending { stream_id, code }
        ]
    );
}

#[test]
fn datagrams() {
    let (mut client, mut server) = open(100);
    client.write(TransportAction::SendDatagram(Bytes::from_static(b"abc")));
    carry(&mut client, &mut server, 100);
    let datagram = TransportInput::Datagram(Bytes::from_static(b"abc"));
    assert_eq!(server.news(), [datagram]);
    // Of another session, and of none.
    server.read(TransportInput::Datagram(Bytes::from_static(b"\x01abc")));
    server.read(TransportInput::Datagram(Bytes::new()));
    assert_eq!(server.news(), []);
    for (size, left) in [(None, None), (Some(0), None), (Some(1), Some(0))] {
        client.read(TransportInput::MaxDatagramSize(size));
        assert_eq!(
            client.inputs().first(),
            Some(&TransportInput::MaxDatagramSize(left))
        );
    }
}

/// They can overtake the request. There is a limit for each kind.
#[test]
fn what_comes_before_the_handshake_is_through() {
    let mut server = End::server(Version::ALL).with_credit();
    for number in 0..40 {
        server.feed(6 + 4 * number, b"\x40\x54\x00early", 100);
        server.read(TransportInput::Datagram(Bytes::from_static(b"\x00early")));
    }
    assert_eq!(server.news(), []);
    let refused = server.actions().into_iter().filter(|action| {
        let code = ResetStreamErrorCode::new(code::BUFFERED_STREAM_REJECTED);
        matches!(action, TransportAction::StopSending { code: this, .. } if *this == code)
    });
    assert_eq!(refused.count(), 24);
    server.feed(2, &settings(), 100);
    server.feed(0, &request_of(&["moqt-22"]), 100);
    let news = server.news();
    let count = |is: fn(&TransportInput) -> bool| news.iter().filter(|input| is(input)).count();
    assert_eq!(
        count(|input| matches!(input, TransportInput::NewUniStream { .. })),
        16
    );
    assert_eq!(
        count(|input| matches!(input, TransportInput::StreamData { .. })),
        16
    );
    assert_eq!(
        count(|input| matches!(input, TransportInput::Datagram(_))),
        16
    );
    // Now QUIC reads on.
    let on = |action: &TransportAction| {
        matches!(action, TransportAction::SetReadable { enabled: true, .. })
    };
    assert_eq!(
        server.actions().iter().filter(|action| on(action)).count(),
        16
    );
}

// --- The end

#[rstest]
fn the_end_is_a_capsule(#[values(1, 10_000)] size: usize) {
    let (mut client, mut server) = open(size);
    let code = SessionCloseErrorCode::new(3);
    // 1,024 bytes are allowed, and this has two for each letter but the first.
    let reason = format!("a{}", "é".repeat(1000));
    client.write(TransportAction::CloseSession { code, reason });
    // What the server does now has no effect.
    client.read(TransportInput::Datagram(Bytes::from_static(b"\x00abc")));
    assert_eq!(client.inputs(), []);
    one_way(&mut client, &mut server, size);
    server.news();
    // The session gets what QUIC has before it learns that this is the end.
    server.feed(6, b"\x40\x54\x00late", 100);
    assert!(server.http3.handle_quiet());
    let news = server.news();
    assert_eq!(news.len(), 3);
    let code = Some(code);
    assert_eq!(news.last(), Some(&TransportInput::SessionEnd { code }));
    assert!(!server.http3.handle_quiet());
    // Whoever began with it ends QUIC, when it knows that the other one knows.
    assert!(!client.http3.is_over() && !server.http3.is_over());
    one_way(&mut server, &mut client, size);
    assert!(!client.http3.is_over());
    let stream_id = REQUEST;
    client.read(TransportInput::Finished { stream_id });
    assert!(client.http3.is_over() && !server.http3.is_over());
    carry(&mut client, &mut server, size);
    assert!(client.http3.is_over() && server.http3.is_over());
    assert_eq!(client.inputs(), []);
}

/// The session gets that as well, however much QUIC may have. But a peer that goes on after the end
/// does not keep the session.
#[rstest]
fn paused_streams_are_read_at_the_end(#[values(true, false)] goes_on: bool) {
    /// With a large window.
    const UNREAD: usize = 16 << 20;
    let (mut client, mut server) = open(100);
    let code = SessionCloseErrorCode::new(3);
    server.feed(6, b"\x40\x54\x00a", 100);
    server.feed(10, b"\x40\x54\x00b", 100);
    let (first, second) = (StreamId::Peer(6), StreamId::Peer(10));
    for (stream_id, enabled) in [(first, false), (second, false), (second, true)] {
        server.write(TransportAction::SetReadable { stream_id, enabled });
    }
    server.news();
    server.actions();
    client.write(TransportAction::CloseSession {
        code,
        reason: String::new(),
    });
    one_way(&mut client, &mut server, 100);

    assert!(server.http3.handle_quiet());
    let stream_id = first;
    let enabled = true;
    let resume = TransportAction::SetReadable { stream_id, enabled };
    assert_eq!(server.actions(), [resume]);
    // The session has no room, but that does not matter any more.
    let enabled = false;
    server.write(TransportAction::SetReadable { stream_id, enabled });
    assert_eq!((server.actions(), server.news()), (vec![], vec![]));

    let code = Some(code);
    let end = TransportInput::SessionEnd { code };
    let rest = Bytes::from(vec![7; UNREAD]);
    server.read(data_of(first, &rest, !goes_on));
    assert_eq!(server.news(), [data_of(first, &rest, !goes_on)]);
    if goes_on {
        server.now += REST - Duration::from_millis(1);
        server.read(data_of(first, b"c", false));
        assert_eq!(server.news(), [data_of(first, b"c", false)]);
        server.now += Duration::from_millis(1);
        server.read(data_of(first, b"d", false));
    } else {
        assert!(server.http3.handle_quiet());
    }
    assert_eq!(server.news(), [end]);
    assert!(!server.http3.handle_quiet());
}

/// The peer has ended the session, and something of any kind comes again and again, so QUIC is never
/// quiet and no timer runs. That does not keep the session, nor the connection after it. With
/// `None`, it is the timer that ends both.
#[rstest]
#[case::datagrams(Some(TransportInput::Datagram(Bytes::from_static(b"\x00abc"))))]
#[case::streams(Some(TransportInput::NewUniStream { stream_id: StreamId::Peer(14) }))]
#[case::data(Some(data_of(StreamId::Peer(6), b"c", false)))]
#[case::resets(Some(TransportInput::ResetStream {
    stream_id: StreamId::Peer(6),
    code: ResetStreamErrorCode::new(0x52e4a40fa8db),
}))]
#[case::stops(Some(TransportInput::StopSending {
    stream_id: StreamId::Peer(4),
    code: ResetStreamErrorCode::new(0x52e4a40fa8db),
}))]
#[case::credit(Some(TransportInput::UniStreamCredit { additional: 1 }))]
#[case::datagram_size(Some(TransportInput::MaxDatagramSize(Some(1300))))]
#[case::written(Some(TransportInput::Written { stream_id: StreamId::Peer(0), total: 1 }))]
#[case::nothing(None)]
fn a_peer_that_goes_on_after_the_end(#[case] input: Option<TransportInput>) {
    const STEP: Duration = Duration::from_millis(1);
    let (mut client, mut server) = open(100);
    server.feed(6, b"\x40\x54\x00a", 100);
    let code = SessionCloseErrorCode::new(3);
    client.write(TransportAction::CloseSession {
        code,
        reason: String::new(),
    });
    one_way(&mut client, &mut server, 100);
    server.inputs();
    server.actions();
    let wait = |server: &mut End, time| {
        let Some(input) = &input else {
            server.now += time;
            if server
                .http3
                .poll_timeout()
                .is_some_and(|at| at <= server.now)
            {
                server.wait(Duration::ZERO);
            }
            return;
        };
        server.now += time;
        server.read(input.clone());
    };
    let is_end = |input: &TransportInput| matches!(input, TransportInput::SessionEnd { .. });

    wait(&mut server, REST - STEP);
    assert!(!server.inputs().iter().any(is_end));
    wait(&mut server, STEP);
    let code = Some(code);
    assert_eq!(server.inputs(), [TransportInput::SessionEnd { code }]);
    assert!(!server.http3.is_over());

    // We have said that we know, and the client should end QUIC now.
    wait(&mut server, FAREWELL - STEP);
    assert!(!server.http3.is_over());
    wait(&mut server, STEP);
    assert!(server.http3.is_over());
    assert_eq!(server.inputs(), []);
    assert_eq!(server.http3.poll_timeout(), None);
}

/// A client that never asks for a session cannot hold up the end of the handshake either.
#[test]
fn a_handshake_with_much_input() {
    let mut server = End::server(Version::ALL).with_credit();
    let input = TransportInput::BidiStreamCredit { additional: 1 };
    server.now += HANDSHAKE - Duration::from_millis(1);
    server.read(input.clone());
    assert_eq!(server.event(), None);
    server.now += Duration::from_millis(1);
    server.read(input);
    assert_eq!(server.event(), Some(Err(WebTransportError::TimedOut)));
    assert!(server.http3.is_over());
}

/// Neither gives up before the other one has its capsule. The end of QUIC would overtake it.
#[test]
fn both_end_the_session() {
    let (mut client, mut server) = open(100);
    let close = TransportAction::CloseSession {
        code: SessionCloseErrorCode::new(7),
        reason: String::new(),
    };
    client.write(close.clone());
    server.write(close);
    let (from_client, from_server) = (client.actions(), server.actions());
    for (end, actions) in [(&mut client, from_server), (&mut server, from_client)] {
        let [
            TransportAction::WriteStreamData {
                data, fin: true, ..
            },
        ] = &actions[..]
        else {
            panic!("{actions:?}");
        };
        let stream_id = end.http3.session.unwrap();
        end.read(data_of(stream_id, data, true));
        end.http3.handle_quiet();
        assert_eq!((end.closed(), end.http3.is_over()), (None, false));
        end.read(TransportInput::Finished { stream_id });
        assert_eq!(end.closed(), Some(NO_ERROR));
        assert!(end.http3.is_over());
    }
}

#[test]
fn a_long_reason_becomes_shorter() {
    let reason = format!("a{}", "é".repeat(1000));
    let frame = close_capsule(SessionCloseErrorCode::new(u64::MAX), &reason);
    // Of the frame 3 bytes, of the capsule 4, and the code.
    assert_eq!(frame.len(), 3 + 4 + 4 + 1023);
    let (code, reason) = messages::read_close_session(&frame[3 + 4..]).unwrap();
    assert_eq!((code, reason.len()), (u32::MAX, 1023));
}

/// The peer has the end, but says nothing.
#[test]
fn a_peer_that_does_not_close() {
    let (mut client, _) = open(100);
    let close = TransportAction::CloseSession {
        code: SessionCloseErrorCode::NO_ERROR,
        reason: String::new(),
    };
    client.write(close.clone());
    let stream_id = REQUEST;
    client.read(TransportInput::Finished { stream_id });
    client.wait(SHORT_FAREWELL);
    assert_eq!(client.closed(), Some(NO_ERROR));

    let (mut client, _) = open(100);
    client.write(close);
    client.wait(SHORT_FAREWELL);
    assert_eq!(client.closed(), None);
    client.wait(FAREWELL);
    assert_eq!(client.closed(), Some(NO_ERROR));
}

/// Without a capsule.
#[test]
fn other_ends() {
    let end = |input| {
        let (_, mut server) = open(100);
        server.news();
        let is_of_quic = matches!(input, TransportInput::SessionEnd { .. });
        server.read(input);
        server.http3.handle_quiet();
        let error = server.http3.error().cloned();
        let [TransportInput::SessionEnd { code }] = server.news()[..] else {
            panic!("no end");
        };
        // Without QUIC, there is nobody to answer.
        assert_eq!(server.http3.is_over(), is_of_quic);
        if !is_of_quic {
            assert_eq!(server.actions(), [write(StreamId::Peer(0), b"", true)]);
        }
        // The client should end QUIC now, but it does not.
        server.read(TransportInput::Datagram(Bytes::from_static(b"\x00abc")));
        server.wait(FAREWELL);
        assert!(server.http3.is_over());
        assert_eq!(server.inputs(), []);
        (code, error)
    };
    let stream_id = StreamId::Peer(0);
    let no_error = Some(SessionCloseErrorCode::NO_ERROR);
    assert_eq!(end(data_of(stream_id, b"", true)), (no_error, None));
    let code = ResetStreamErrorCode::new(0x10c);
    let reset = TransportInput::ResetStream { stream_id, code };
    assert_eq!(end(reset), (None, Some(WebTransportError::Reset)));
    for (code, told) in [
        (Some(NO_ERROR), no_error),
        (
            Some(messages::to_http3(3)),
            Some(SessionCloseErrorCode::new(3)),
        ),
        (Some(code::MESSAGE_ERROR), None),
        (None, None),
    ] {
        let code = code.map(SessionCloseErrorCode::new);
        assert_eq!(end(TransportInput::SessionEnd { code }), (told, None));
    }
}

/// QUIC says why, not HTTP/3.
#[test]
fn quic_ends_during_the_handshake() {
    let mut client = End::client(Version::ALL).with_credit();
    client.read(TransportInput::SessionEnd { code: None });
    assert_eq!(client.event(), None);
    assert!(client.http3.is_over());
    assert_eq!(client.inputs(), []);
}

// --- Peers that break the rules

#[rstest]
// No settings first, other settings, and settings twice.
#[case(6, b"\x00\x07\x01\x00", 0x105)]
#[case(6, b"\x00\x04\x01\x40", 0x109)]
#[case(2, b"\x04\x00", 0x105)]
// Not on this stream.
#[case(2, b"\x00\x00", 0x105)]
// A second control stream.
#[case(6, b"\x00", 0x103)]
// A frame of the session that is too long, and one that must not be there.
#[case(0, b"\x04\x00", 0x105)]
#[case(0, b"\x00\x09\x68\x43\x80\x01\x00\x01", 0x107)]
// The reason is no UTF-8.
#[case(0, b"\x00\x08\x68\x43\x05\x00\x00\x00\x00\xff", 0x10e)]
fn a_peer_that_breaks_the_rules(#[case] id: u64, #[case] bytes: &[u8], #[case] code: u64) {
    let is_first = bytes.starts_with(b"\x00\x07") || bytes.starts_with(b"\x00\x04");
    for size in [1, 100] {
        let (_, mut server) = open(100);
        if is_first {
            server = End::server(Version::ALL).with_credit();
        }
        server.news();
        if id == 6 {
            server.feed(id, bytes, size);
        } else {
            server.go_on(id, bytes, size);
        }
        assert_eq!(server.closed(), Some(code), "{:?}", server.http3.error());
        let error = server.http3.error().unwrap();
        assert!(matches!(error, WebTransportError::BrokenRules { .. }));
        if is_first {
            assert!(server.event().unwrap().is_err());
            assert_eq!(server.inputs(), []);
        } else {
            let code = None;
            assert_eq!(server.news(), [TransportInput::SessionEnd { code }]);
        }
    }
}

/// These two have to stay open.
#[test]
fn a_control_stream_that_ends() {
    let end = |input| {
        let (_, mut server) = open(100);
        server.read(input);
        server.closed()
    };
    let stream_id = StreamId::Peer(2);
    let code = ResetStreamErrorCode::new(0);
    let expected = Some(code::CLOSED_CRITICAL_STREAM);
    assert_eq!(end(data_of(stream_id, b"", true)), expected);
    assert_eq!(
        end(TransportInput::ResetStream { stream_id, code }),
        expected
    );
    let stream_id = CONTROL;
    assert_eq!(
        end(TransportInput::StopSending { stream_id, code }),
        expected
    );
}

/// Extensions of HTTP/3, and of the compression that we do not use.
#[test]
fn what_we_do_not_know_does_no_harm() {
    let (_, mut server) = open(100);
    server.news();
    // Both streams of the compression, but no third one.
    server.feed(6, b"\x02\x3f\xe1\x1f", 1);
    server.feed(10, b"\x03", 1);
    assert_eq!(server.actions(), []);
    // An unknown type, and a session that is not there.
    for (id, bytes) in [(14, &b"\x21\x01"[..]), (18, b"\x40\x54\x04")] {
        server.feed(id, bytes, 100);
        let stream_id = StreamId::Peer(id);
        let code = ResetStreamErrorCode::new(code::STREAM_CREATION_ERROR);
        let stop = TransportAction::StopSending { stream_id, code };
        assert_eq!(server.actions(), [stop]);
    }
    // Other frames, and another capsule in two DATA frames.
    server.go_on(2, b"\x21\x03abc\x07\x01\x00", 1);
    server.go_on(0, b"\x21\x03abc\x00\x03\x17\x04a\x00\x03bcd\x01\x00", 1);
    assert_eq!((server.news(), server.actions()), (vec![], vec![]));
    assert_eq!(server.http3.state, State::Open);
    server.feed(22, b"\x02", 1);
    assert_eq!(server.closed(), Some(code::STREAM_CREATION_ERROR));
}

/// Streams that nobody wants leave nothing behind.
#[test]
fn refused_streams_are_forgotten() {
    let (_, mut server) = open(100);
    let before = server.http3.others.len();
    for number in 1..1000 {
        server.feed(2 + 4 * number, b"\x21", 1);
        server.feed(4 * number, b"\x01", 1);
        let stream_id = StreamId::Peer(4 * number + 2002);
        server.read(TransportInput::NewUniStream { stream_id });
        server.read(data_of(stream_id, b"\x40", true));
    }
    assert_eq!(server.http3.others.len(), before);
    assert_eq!(server.news(), []);
}

/// It must never panic, and always say how it ends.
#[test]
fn garbage() {
    let mut state = 1_u64;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let (settings, request) = (settings(), request_of(&["moqt-22"]));
    for round in 0..20_000 {
        let mut end = if round % 2 == 0 {
            End::server(Version::ALL).with_credit()
        } else {
            End::client(Version::ALL).with_credit()
        };
        let peer = end.is_server ^ 1;
        for number in 0..4 {
            let id = 4 * number + random(2) * 2 + peer;
            let mut bytes = match random(4) {
                0 => settings.clone(),
                1 => request.clone(),
                2 => b"\x40\x54\x00".to_vec(),
                _ => (0..random(20)).map(|_| random(70) as u8).collect(),
            };
            if !bytes.is_empty() && random(2) == 0 {
                let index = random(bytes.len() as u64) as usize;
                bytes[index] = random(256) as u8;
            }
            end.feed(id, &bytes, 1 + random(50) as usize);
            end.read(data_of(REQUEST, &bytes, random(9) == 0));
            end.read(TransportInput::Datagram(bytes.into()));
        }
        end.wait(HANDSHAKE);
        end.wait(FAREWELL);
        let is_open = match end.event() {
            Some(Ok(_)) => !end.http3.is_over(),
            Some(Err(_)) => false,
            None => panic!("no event"),
        };
        assert_eq!(end.closed().is_none(), is_open);
        assert!(end.http3.others.len() < 10);
    }
}

// --- The URI

#[test]
fn the_uri_becomes_an_https_uri_and_comes_back() {
    for (uri, url, back) in [
        ("moqt://a.test/x/y?z=1", "https://a.test/x/y?z=1", None),
        (
            "moqt://a.test:1/x#f",
            "https://a.test:1/x",
            Some("moqt://a.test:1/x"),
        ),
        ("moqt://a.test", "https://a.test/", Some("moqt://a.test/")),
        (
            "moqt://a.test?z",
            "https://a.test/?z",
            Some("moqt://a.test/?z"),
        ),
        ("moqt://[::1]:4433/", "https://[::1]:4433/", None),
    ] {
        let request = request(&uri.parse().unwrap(), Version::ALL).unwrap();
        let ours = format!("https://{}{}", request.authority, request.path);
        assert_eq!(ours, url);
        assert_eq!(
            http3::uri(&request).unwrap().to_string(),
            back.unwrap_or(uri)
        );
    }
    // A space, and a letter that has to be escaped.
    for uri in [
        "moqt://a.test/a b",
        "moqt://a.test/\u{e9}",
        "moqt://\u{e9}.test/",
    ] {
        let error = request(&uri.parse().unwrap(), Version::ALL).unwrap_err();
        assert!(matches!(error, WebTransportError::WrongRequest { .. }));
    }
}
