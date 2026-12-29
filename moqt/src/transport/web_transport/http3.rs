use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput, TransportType, Version,
};
use sansio::Protocol;
use web_transport_proto::http::StatusCode;
use web_transport_proto::{
    Capsule, ConnectRequest, ConnectResponse, Frame, Settings, StreamUni, VarInt, error_from_http3,
    error_to_http3,
};

use super::WebTransportError;
use super::parts::{Broken, Part, Parts, Treat};
use crate::MoQUri;
use crate::transport::Connected;

/// How long the peer may take for HTTP/3 and WebTransport.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// How long the peer may take to see why the session has ended.
const FAREWELL: Duration = Duration::from_secs(1);

/// The same if its QUIC has the reason already.
const SHORT_FAREWELL: Duration = Duration::from_millis(100);

/// Streams and datagrams of the peer can overtake the handshake. So many of each wait for it.
const MAX_EARLY: usize = 16;

/// The reason for the end has at most so many bytes.
const MAX_REASON: usize = 1024;

/// Up to this size, the first data goes into one piece with the header of its stream.
const SMALL: usize = 1024;

/// The session has the ID of the stream with its CONNECT request. We have one session on each
/// connection, and that is the first request.
const SESSION_ID: VarInt = VarInt::from_u32(0);

/// In front of each stream of the session: a type of two bytes, and the ID.
const HEADER_LENGTH: usize = 3;

/// In front of each datagram: the ID, divided by 4.
const DATAGRAM_HEADER: u8 = 0;

// The core counts its own streams from 0. These two are ours.
const CONTROL: StreamId = StreamId::Local(u64::MAX);
const REQUEST: StreamId = StreamId::Local(u64::MAX - 1);

/// The capsule that ends a session.
const CLOSE: u64 = 0x2843;

/// HTTP/3 ends a connection with it that has done its work.
pub(super) const NO_ERROR: u64 = 0x100;

/// Other codes of RFC 9114, 8.1, and of WebTransport.
mod code {
    pub(super) const STREAM_CREATION_ERROR: u64 = 0x103;
    pub(super) const CLOSED_CRITICAL_STREAM: u64 = 0x104;
    pub(super) const FRAME_UNEXPECTED: u64 = 0x105;
    pub(super) const EXCESSIVE_LOAD: u64 = 0x107;
    pub(super) const SETTINGS_ERROR: u64 = 0x109;
    pub(super) const REQUEST_REJECTED: u64 = 0x10b;
    pub(super) const REQUEST_INCOMPLETE: u64 = 0x10d;
    pub(super) const MESSAGE_ERROR: u64 = 0x10e;
    pub(super) const BUFFERED_STREAM_REJECTED: u64 = 0x3994_bd84;
}

/// HTTP/3 and WebTransport between a connection of QUIC and one session. No I/O here.
///
/// Both sides speak in the messages of the core. Those of QUIC come in with `handle_read`,
/// and what is left for the session comes out of `poll_read`. The actions of the session go
/// into `handle_write`, and come out of `poll_write` for QUIC. `poll_event` says once what the
/// handshake has settled.
#[derive(Debug)]
pub(super) struct Http3 {
    now: Instant,
    side: Side,
    state: State,
    deadline: Option<Instant>,
    supports_datagrams: bool,
    has_control: bool,
    /// Of the client: QUIC lets it open the stream for its request.
    has_request: bool,
    /// The peer has sent its settings.
    has_settings: bool,
    /// The stream of the session itself, as soon as there is one.
    session: Option<StreamId>,
    /// The peer has sent its request or its answer.
    has_headers: bool,
    /// The peer has ended the session.
    has_ended: bool,
    /// QUIC of the peer has all that we have to say about the session.
    is_known: bool,
    /// The peer was the first to end the session, so it ends QUIC too.
    has_agreed: bool,
    /// Of the server: it waits for the settings.
    request: Option<Bytes>,
    frames: Parts,
    capsules: Parts,

    /// Streams that the session does not know. All others are its own.
    others: HashMap<StreamId, Other>,
    /// Streams of the session on which nothing was sent yet, and the header is missing. The
    /// value says whether it has only one direction.
    ///
    /// The header has to wait for the first data. A transport may open streams before the
    /// session needs them, and some peers read their streams one after the other: such a peer
    /// would wait for the data of that one.
    unsent: HashMap<StreamId, bool>,
    /// Streams of the peer that came before the handshake was through.
    early: Vec<StreamId>,
    early_datagrams: usize,

    uni_credit: u64,
    bidi_credit: u64,
    /// It has changed.
    max_datagram_size: Option<Option<usize>>,
    /// For the session, as soon as there is one.
    inputs: VecDeque<TransportInput>,
    actions: VecDeque<TransportAction>,
    event: Option<Result<Connected, WebTransportError>>,
    error: Option<WebTransportError>,
}

/// Who begins.
#[derive(Debug)]
pub(super) enum Side {
    /// It offers these versions.
    Client(Box<ConnectRequest>, Vec<Version>),
    Server(Vec<Version>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Handshake,
    Open,
    /// The peer has ended the session. The session gets what is here before it learns that.
    Ending(Option<SessionCloseErrorCode>),
    /// We have told the peer that there is no session any more, and why. Whoever began with
    /// that ends QUIC when it hears the same. Or when it takes too long. If both began, each of
    /// them waits until the other one has its capsule.
    Closing,
    /// Of QUIC, too.
    Over,
}

/// A stream that the session does not know.
#[derive(Debug)]
enum Other {
    /// The peer has opened it. We do not know yet what for.
    New {
        header: Bytes,
        /// The peer does not want our half.
        stopped: Option<u64>,
    },
    /// The control stream of the peer.
    Control(Parts),
    /// Our own, or one for the compression of headers, which we do not use.
    Quiet,
    Session,
}

/// What a new stream is for.
enum Purpose {
    Session,
    Control,
    Compression,
    Request,
    /// Something that we do not know, or for a session that is not there.
    Nothing,
}

/// `None`: more has to come first.
fn purpose(mut bytes: &[u8], is_uni: bool) -> Option<Purpose> {
    let kind = VarInt::decode(&mut bytes).ok()?;
    let is_for_session = if is_uni {
        StreamUni(kind) == StreamUni::WEBTRANSPORT
    } else {
        Frame(kind) == Frame::WEBTRANSPORT
    };
    if is_for_session {
        let session_id = VarInt::decode(&mut bytes).ok()?;
        let is_ours = session_id == SESSION_ID;
        return Some(if is_ours {
            Purpose::Session
        } else {
            Purpose::Nothing
        });
    }
    if !is_uni {
        return Some(Purpose::Request);
    }
    Some(match StreamUni(kind) {
        StreamUni::CONTROL => Purpose::Control,
        StreamUni::QPACK_ENCODER | StreamUni::QPACK_DECODER => Purpose::Compression,
        _ => Purpose::Nothing,
    })
}

/// What comes after so many numbers. They may be longer than ours.
fn after(numbers: usize, mut bytes: Bytes) -> Bytes {
    for _ in 0..numbers {
        let _ = VarInt::decode(&mut bytes); // They are there.
    }
    bytes
}

fn header(is_uni: bool) -> BytesMut {
    let mut header = BytesMut::with_capacity(HEADER_LENGTH);
    if is_uni {
        StreamUni::WEBTRANSPORT.encode(&mut header);
    } else {
        Frame::WEBTRANSPORT.encode(&mut header);
    }
    SESSION_ID.encode(&mut header);
    header
}

// --- The request

/// Offers these versions.
pub(super) fn request(
    uri: &MoQUri,
    versions: &[Version],
) -> Result<ConnectRequest, url::ParseError> {
    let url = format!("https://{}{}", uri.authority(), uri.path());
    let url: url::Url = url.parse()?;
    let protocols = versions.iter().map(|version| version.alpn().to_owned());
    Ok(ConnectRequest::new(url).with_protocols(protocols))
}

/// The first one of ours that the client offers.
fn choose(request: &ConnectRequest, versions: &[Version]) -> Option<Version> {
    let mut versions = versions.iter().copied();
    versions.find(|version| request.protocols.iter().any(|name| name == version.alpn()))
}

/// What the client wants to have.
fn uri(request: &ConnectRequest) -> Option<MoQUri> {
    let url = request.url.as_str().strip_prefix("https")?;
    format!("moqt{url}").parse().ok()
}

// --- Codes

/// WebTransport has only 32 bits for the codes of an application. All of MOQT fit.
fn to_u32(code: u64) -> u32 {
    u32::try_from(code).unwrap_or(u32::MAX)
}

fn to_http3(code: ResetStreamErrorCode) -> ResetStreamErrorCode {
    ResetStreamErrorCode::new(error_to_http3(to_u32(code.0)))
}

/// A code that is not one of WebTransport comes from HTTP/3 itself, and says nothing to a
/// session.
fn from_http3(code: ResetStreamErrorCode) -> ResetStreamErrorCode {
    let code = error_from_http3(code.0);
    code.map_or(ResetStreamErrorCode::INTERNAL_ERROR, |code| {
        ResetStreamErrorCode::new(code.into())
    })
}

/// Of a connection that ended without a word of WebTransport.
fn closed_by_http3(code: u64) -> Option<SessionCloseErrorCode> {
    match error_from_http3(code) {
        Some(code) => Some(SessionCloseErrorCode::new(code.into())),
        None => (code == NO_ERROR).then_some(SessionCloseErrorCode::NO_ERROR),
    }
}

/// A DATA frame with the capsule.
fn close_capsule(code: SessionCloseErrorCode, mut reason: String) -> Bytes {
    let mut length = reason.len().min(MAX_REASON);
    while !reason.is_char_boundary(length) {
        length -= 1;
    }
    reason.truncate(length);
    let code = to_u32(code.0);
    let mut capsule = Vec::new();
    Capsule::CloseWebTransportSession { code, reason }.encode(&mut capsule);
    let mut frame = Vec::new();
    Frame::DATA.encode(&mut frame);
    VarInt::from_u32(u32::try_from(capsule.len()).unwrap_or(u32::MAX)).encode(&mut frame);
    frame.extend_from_slice(&capsule);
    frame.into()
}

impl Http3 {
    /// After the handshake of QUIC, on a connection that is for HTTP/3.
    pub(super) fn new(now: Instant, side: Side, supports_datagrams: bool) -> Self {
        Self {
            now,
            side,
            state: State::Handshake,
            deadline: Some(now + HANDSHAKE),
            supports_datagrams,
            has_control: false,
            has_request: false,
            has_settings: false,
            session: None,
            has_headers: false,
            has_ended: false,
            is_known: false,
            has_agreed: false,
            request: None,
            frames: Parts::default(),
            capsules: Parts::default(),
            others: HashMap::new(),
            unsent: HashMap::new(),
            early: Vec::new(),
            early_datagrams: 0,
            uni_credit: 0,
            bidi_credit: 0,
            max_datagram_size: None,
            inputs: VecDeque::new(),
            actions: VecDeque::new(),
            event: None,
            error: None,
        }
    }

    /// Also QUIC, as soon as it has the last actions.
    pub(super) fn is_over(&self) -> bool {
        self.state == State::Over
    }

    /// Why the session was lost, if QUIC does not know it.
    pub(super) fn error(&self) -> Option<&WebTransportError> {
        self.error.as_ref()
    }

    /// QUIC has no more input now. Returns whether that changes something.
    pub(super) fn handle_quiet(&mut self) -> bool {
        let State::Ending(code) = self.state else {
            return false;
        };
        self.inputs.push_back(TransportInput::SessionEnd { code });
        self.agree();
        true
    }

    // --- The end

    fn close_quic(&mut self, code: u64, reason: &str) {
        self.state = State::Over;
        self.deadline = None;
        self.actions.push_back(TransportAction::CloseSession {
            code: SessionCloseErrorCode::new(code),
            reason: reason.to_owned(),
        });
    }

    fn close_later(&mut self) {
        self.state = State::Closing;
        self.deadline = Some(self.now + FAREWELL);
    }

    /// The peer has ended the session. It ends QUIC as well when it hears that we know.
    ///
    /// We could do that at once. But the end of QUIC does not wait for what is under way, and
    /// `quinn` cannot even send it as long as the network takes no more data.
    fn agree(&mut self) {
        self.has_agreed = true;
        if let Some(stream_id) = self.session {
            self.write(stream_id, Bytes::new(), true);
        }
        self.close_later();
    }

    /// There will be no session, or not any more.
    fn fail(&mut self, code: u64, error: WebTransportError) {
        match self.state {
            State::Handshake => {
                self.event = Some(Err(error.clone()));
                self.inputs.clear();
            }
            State::Open | State::Ending(_) => {
                let code = None;
                self.inputs.push_back(TransportInput::SessionEnd { code });
            }
            State::Closing | State::Over => {}
        }
        log::debug!("{error}");
        self.close_quic(code, &error.to_string());
        self.error = Some(error);
    }

    fn break_off(&mut self, code: u64, reason: impl Into<String>) {
        let reason = reason.into();
        self.fail(code, WebTransportError::BrokenRules { reason });
    }

    fn on_broken(&mut self, broken: Broken) {
        match broken {
            Broken::TooLong => self.break_off(code::EXCESSIVE_LOAD, "a frame is too long"),
            Broken::Unexpected(kind) => {
                let reason = format!("a frame of the type {kind:#x} at the wrong place");
                self.break_off(code::FRAME_UNEXPECTED, reason);
            }
        }
    }

    /// The peer has ended the session, or its half of that stream.
    fn on_session_end(&mut self, code: Option<SessionCloseErrorCode>) {
        // The first one counts: after the capsule comes the end of the stream.
        if std::mem::replace(&mut self.has_ended, true) {
            return;
        }
        match self.state {
            State::Handshake => {
                self.break_off(code::REQUEST_INCOMPLETE, "the request ends too early");
            }
            State::Open => self.state = State::Ending(code),
            State::Closing if self.is_known => self.close_quic(NO_ERROR, ""),
            State::Closing | State::Ending(_) | State::Over => {}
        }
    }

    // --- The handshake

    fn write(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        self.actions.push_back(TransportAction::WriteStreamData {
            stream_id,
            data,
            fin,
        });
    }

    fn open_control(&mut self) {
        self.has_control = true;
        self.others.insert(CONTROL, Other::Quiet);
        self.actions.push_back(TransportAction::CreateUniStream {
            stream_id: CONTROL,
            priority: SendPriority::Control,
        });
        let mut settings = Settings::default();
        settings.enable_webtransport(1);
        let mut data = Vec::new();
        settings.encode(&mut data);
        self.write(CONTROL, data.into(), false);
    }

    /// `frame` is complete.
    fn on_settings(&mut self, frame: &[u8]) {
        self.has_settings = true;
        let mut stream = Vec::with_capacity(1 + frame.len());
        StreamUni::CONTROL.encode(&mut stream);
        stream.extend_from_slice(frame);
        let settings = match Settings::decode(&mut &stream[..]) {
            Ok(settings) => settings,
            Err(error) => return self.break_off(code::SETTINGS_ERROR, error.to_string()),
        };
        if settings.supports_webtransport() == 0 {
            return self.fail(NO_ERROR, WebTransportError::NotSupported);
        }
        if let Side::Client(request, _) = &mut self.side {
            **request = request.clone().with_peer_settings(&settings);
        }
        self.ask();
        self.answer();
    }

    /// The client needs the settings of the server first.
    fn ask(&mut self) {
        let Side::Client(request, _) = &self.side else {
            return;
        };
        if !self.has_settings || !self.has_request || self.session.is_some() {
            return;
        }
        let mut data = Vec::new();
        if let Err(error) = request.encode(&mut data) {
            let reason = error.to_string();
            return self.fail(NO_ERROR, WebTransportError::WrongRequest { reason });
        }
        self.session = Some(REQUEST);
        self.others.insert(REQUEST, Other::Session);
        self.actions.push_back(TransportAction::CreateBidiStream {
            stream_id: REQUEST,
            priority: SendPriority::Control,
        });
        self.write(REQUEST, data.into(), false);
    }

    /// Also the server.
    fn answer(&mut self) {
        let (Side::Server(versions), Some(stream_id)) = (&self.side, self.session) else {
            return;
        };
        if !self.has_settings || self.state != State::Handshake {
            return;
        }
        let Some(frame) = self.request.take() else {
            return;
        };
        let refused = match ConnectRequest::decode(&mut &frame[..]) {
            Ok(request) => match (choose(&request, versions), uri(&request)) {
                (Some(version), Some(uri)) => {
                    let response = ConnectResponse::default().with_protocol(version.alpn());
                    self.respond(stream_id, &response, false);
                    return self.begin(Some(version), Some(uri));
                }
                (None, _) => WebTransportError::NoCommonVersion,
                (_, None) => WebTransportError::WrongRequest {
                    reason: "its URI is not one of MOQT".to_owned(),
                },
            },
            Err(error) => WebTransportError::WrongRequest {
                reason: error.to_string(),
            },
        };
        log::debug!("{refused}");
        self.event = Some(Err(refused.clone()));
        self.error = Some(refused);
        self.respond(stream_id, &StatusCode::BAD_REQUEST.into(), true);
        self.inputs.clear();
        self.close_later();
    }

    fn respond(&mut self, stream_id: StreamId, response: &ConnectResponse, fin: bool) {
        let mut data = Vec::new();
        if let Err(error) = response.encode(&mut data) {
            log::error!("no answer to the client: {error}"); // Ours always work.
        }
        self.write(stream_id, data.into(), fin);
    }

    fn on_response(&mut self, frame: &[u8]) {
        let response = match ConnectResponse::decode(&mut &frame[..]) {
            Ok(response) => response,
            Err(error) => return self.break_off(code::MESSAGE_ERROR, error.to_string()),
        };
        if response.status.is_informational() {
            return; // Another one follows.
        }
        self.has_headers = true;
        if !response.status.is_success() {
            let status = response.status.as_u16();
            return self.fail(NO_ERROR, WebTransportError::Rejected { status });
        }
        let Side::Client(_, versions) = &self.side else {
            return;
        };
        // `None`: it has chosen none, or one that we did not offer.
        let version = response.protocol.as_deref().and_then(Version::from_alpn);
        let version = version.filter(|version| versions.contains(version));
        self.begin(version, None);
    }

    fn begin(&mut self, version: Option<Version>, uri: Option<MoQUri>) {
        self.state = State::Open;
        self.deadline = None;
        let transport_type = TransportType::WebTransport;
        let mut connected = Connected::new(version, transport_type, self.supports_datagrams);
        connected.uri = uri;
        self.event = Some(Ok(connected));
        for stream_id in std::mem::take(&mut self.early) {
            self.set_readable(stream_id, true);
        }
    }

    fn set_readable(&mut self, stream_id: StreamId, enabled: bool) {
        let action = TransportAction::SetReadable { stream_id, enabled };
        self.actions.push_back(action);
    }

    // --- Streams

    fn on_data(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        // Also after its end: the other half of a stream may go on.
        let Some(other) = self.others.get_mut(&stream_id) else {
            let input = TransportInput::StreamData {
                stream_id,
                data,
                fin,
            };
            return self.inputs.push_back(input);
        };
        match other {
            Other::New { header, .. } => {
                let bytes = if header.is_empty() {
                    data
                } else {
                    [&header[..], &data[..]].concat().into()
                };
                self.on_begin(stream_id, bytes, fin);
            }
            Other::Control(_) => self.on_control(stream_id, data, fin),
            Other::Session => self.on_session(data, fin),
            Other::Quiet => {}
        }
    }

    /// `bytes`: all that has come on this stream.
    fn on_begin(&mut self, stream_id: StreamId, bytes: Bytes, fin: bool) {
        let is_uni = matches!(stream_id, StreamId::Peer(id) if id & 2 != 0);
        let Some(purpose) = purpose(&bytes, is_uni) else {
            if fin {
                self.reject(stream_id, is_uni, NO_ERROR);
            } else if let Some(Other::New { header, .. }) = self.others.get_mut(&stream_id) {
                *header = bytes; // Less than 16.
            }
            return;
        };
        let stopped = match self.others.remove(&stream_id) {
            Some(Other::New { stopped, .. }) => stopped,
            _ => None,
        };
        match purpose {
            Purpose::Session => {
                if self.state == State::Handshake {
                    if self.early.len() == MAX_EARLY {
                        return self.reject(stream_id, is_uni, code::BUFFERED_STREAM_REJECTED);
                    }
                    self.early.push(stream_id);
                    self.set_readable(stream_id, false);
                }
                self.inputs.push_back(if is_uni {
                    TransportInput::NewUniStream { stream_id }
                } else {
                    TransportInput::NewBidiStream { stream_id }
                });
                let data = after(2, bytes);
                if fin || !data.is_empty() {
                    self.on_data(stream_id, data, fin);
                }
                if let Some(code) = stopped {
                    self.on_stopped(stream_id, ResetStreamErrorCode::new(code));
                }
            }
            Purpose::Control => {
                let known = |other: &Other| matches!(other, Other::Control(_));
                if self.others.values().any(known) {
                    let reason = "a second control stream";
                    return self.break_off(code::STREAM_CREATION_ERROR, reason);
                }
                let parts = Parts::default();
                self.others.insert(stream_id, Other::Control(parts));
                self.on_control(stream_id, after(1, bytes), fin);
            }
            Purpose::Compression => {
                // One of each kind.
                let known = |other: &&Other| matches!(other, Other::Quiet);
                if self.others.values().filter(known).count() > 2 {
                    let reason = "too many streams for the compression";
                    return self.break_off(code::STREAM_CREATION_ERROR, reason);
                }
                self.others.insert(stream_id, Other::Quiet);
            }
            Purpose::Request => match self.side {
                Side::Server(_) if stream_id == StreamId::Peer(SESSION_ID.into_inner()) => {
                    self.session = Some(stream_id);
                    self.others.insert(stream_id, Other::Session);
                    self.on_session(bytes, fin);
                }
                Side::Server(_) => self.reject(stream_id, is_uni, code::REQUEST_REJECTED),
                Side::Client(..) => {
                    let reason = "the server opens a stream for a request";
                    self.break_off(code::STREAM_CREATION_ERROR, reason);
                }
            },
            Purpose::Nothing => self.reject(stream_id, is_uni, code::STREAM_CREATION_ERROR),
        }
    }

    /// The session never hears of it.
    fn reject(&mut self, stream_id: StreamId, is_uni: bool, code: u64) {
        self.others.remove(&stream_id);
        let code = ResetStreamErrorCode::new(code);
        if !is_uni {
            self.actions
                .push_back(TransportAction::ResetStream { stream_id, code });
        }
        self.actions
            .push_back(TransportAction::StopSending { stream_id, code });
    }

    fn on_control(&mut self, stream_id: StreamId, mut data: Bytes, fin: bool) {
        loop {
            let Some(Other::Control(frames)) = self.others.get_mut(&stream_id) else {
                return;
            };
            let has_settings = self.has_settings;
            let part = frames.next(&mut data, |kind| {
                let frame = VarInt::from_u64(kind).map(Frame);
                match frame {
                    Ok(Frame::SETTINGS) if !has_settings => Treat::Keep,
                    Ok(Frame::SETTINGS | Frame::DATA | Frame::HEADERS) => Treat::Refuse,
                    // The settings come first.
                    Ok(frame) if !has_settings && !frame.is_grease() => Treat::Refuse,
                    _ => Treat::Skip,
                }
            });
            match part {
                Ok(Some(Part::Whole { bytes, .. })) => self.on_settings(&bytes),
                Ok(Some(Part::Piece(_))) => {}
                Ok(None) => break,
                Err(broken) => return self.on_broken(broken),
            }
            if self.is_over() {
                return;
            }
        }
        if fin {
            self.on_lost_control();
        }
    }

    fn on_lost_control(&mut self) {
        let reason = "the control stream ends";
        self.break_off(code::CLOSED_CRITICAL_STREAM, reason);
    }

    /// The stream of the session itself.
    fn on_session(&mut self, mut data: Bytes, fin: bool) {
        while !self.is_over() {
            let has_headers = self.has_headers;
            let part =
                self.frames
                    .next(&mut data, |kind| match VarInt::from_u64(kind).map(Frame) {
                        Ok(Frame::HEADERS) if !has_headers => Treat::Keep,
                        Ok(Frame::DATA) if has_headers => Treat::Pass,
                        Ok(Frame::DATA | Frame::SETTINGS) => Treat::Refuse,
                        _ => Treat::Skip,
                    });
            match part {
                Ok(Some(Part::Whole { bytes, .. })) => match self.side {
                    Side::Client(..) => self.on_response(&bytes),
                    Side::Server(_) => {
                        self.has_headers = true;
                        self.request = Some(bytes);
                        self.answer();
                    }
                },
                Ok(Some(Part::Piece(piece))) => self.on_capsules(piece),
                Ok(None) => break,
                Err(broken) => return self.on_broken(broken),
            }
        }
        if fin {
            self.on_session_end(Some(SessionCloseErrorCode::NO_ERROR));
        }
    }

    fn on_capsules(&mut self, mut data: Bytes) {
        let treat = |kind| match kind {
            CLOSE => Treat::Keep,
            _ => Treat::Skip,
        };
        while !self.is_over() {
            match self.capsules.next(&mut data, treat) {
                Ok(Some(Part::Whole { bytes, .. })) => match Capsule::decode(&mut &bytes[..]) {
                    Ok(Capsule::CloseWebTransportSession { code, reason }) => {
                        log::debug!("the peer closes the session with {code}: {reason:?}");
                        let code = SessionCloseErrorCode::new(code.into());
                        self.on_session_end(Some(code));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return self.break_off(code::MESSAGE_ERROR, error.to_string());
                    }
                },
                Ok(Some(Part::Piece(_))) => {}
                Ok(None) => return,
                Err(broken) => return self.on_broken(broken),
            }
        }
    }

    fn on_reset(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        match self.others.get(&stream_id) {
            None => {
                let code = from_http3(code);
                self.inputs
                    .push_back(TransportInput::ResetStream { stream_id, code });
            }
            Some(Other::New { .. }) => {
                let is_uni = matches!(stream_id, StreamId::Peer(id) if id & 2 != 0);
                self.reject(stream_id, is_uni, NO_ERROR);
            }
            Some(Other::Control(_)) => self.on_lost_control(),
            Some(Other::Session) => {
                if self.state == State::Open {
                    self.error = Some(WebTransportError::Reset);
                }
                self.on_session_end(None);
            }
            Some(Other::Quiet) => {}
        }
    }

    fn on_stopped(&mut self, stream_id: StreamId, code: ResetStreamErrorCode) {
        match self.others.get_mut(&stream_id) {
            None => {
                let code = from_http3(code);
                self.inputs
                    .push_back(TransportInput::StopSending { stream_id, code });
            }
            Some(Other::New { stopped, .. }) => *stopped = Some(code.0),
            Some(Other::Quiet) => self.on_lost_control(),
            // It still sends, or it will reset its half.
            Some(Other::Session | Other::Control(_)) => {}
        }
    }

    fn on_datagram(&mut self, mut data: Bytes) {
        // Those of other sessions do not concern us.
        let session_id = VarInt::decode(&mut data);
        if session_id.is_ok_and(|id| id.into_inner() == u64::from(DATAGRAM_HEADER)) {
            if self.state == State::Handshake {
                if self.early_datagrams == MAX_EARLY {
                    return;
                }
                self.early_datagrams += 1;
            }
            self.inputs.push_back(TransportInput::Datagram(data));
        }
    }

    fn on_input(&mut self, input: TransportInput) {
        match input {
            TransportInput::UniStreamCredit { mut additional } => {
                if additional > 0 && !self.has_control {
                    additional -= 1;
                    self.open_control();
                }
                self.uni_credit = self.uni_credit.saturating_add(additional);
            }
            TransportInput::BidiStreamCredit { mut additional } => {
                let is_client = matches!(self.side, Side::Client(..));
                if additional > 0 && is_client && !self.has_request {
                    additional -= 1;
                    self.has_request = true;
                    self.ask();
                }
                self.bidi_credit = self.bidi_credit.saturating_add(additional);
            }
            TransportInput::MaxDatagramSize(size) => {
                self.max_datagram_size = Some(size.and_then(|size| size.checked_sub(1)));
            }
            TransportInput::NewUniStream { stream_id }
            | TransportInput::NewBidiStream { stream_id } => {
                let (header, stopped) = (Bytes::new(), None);
                self.others
                    .insert(stream_id, Other::New { header, stopped });
            }
            TransportInput::StreamData {
                stream_id,
                data,
                fin,
            } => self.on_data(stream_id, data, fin),
            TransportInput::ResetStream { stream_id, code } => self.on_reset(stream_id, code),
            TransportInput::StopSending { stream_id, code } => self.on_stopped(stream_id, code),
            TransportInput::Datagram(data) => self.on_datagram(data),
            TransportInput::Written { stream_id, total } => {
                let header = match stream_id {
                    StreamId::Local(_) => HEADER_LENGTH as u64,
                    _ => 0, // The peer has sent it.
                };
                if !self.others.contains_key(&stream_id) && total > header {
                    let total = total - header;
                    self.inputs
                        .push_back(TransportInput::Written { stream_id, total });
                }
            }
            TransportInput::Finished { stream_id } => {
                if !self.others.contains_key(&stream_id) {
                    self.inputs
                        .push_back(TransportInput::Finished { stream_id });
                } else if self.session == Some(stream_id) && self.state == State::Closing {
                    self.is_known = true;
                    if self.has_ended && !self.has_agreed {
                        return self.close_quic(NO_ERROR, "");
                    }
                    // Now the peer only has to read it.
                    let soon = self.now + SHORT_FAREWELL;
                    self.deadline = self.deadline.map(|deadline| deadline.min(soon));
                }
            }
            TransportInput::SessionEnd { code } => {
                if matches!(self.state, State::Open | State::Ending(_)) {
                    let code = match self.state {
                        State::Ending(code) => code,
                        _ => code.and_then(|code| closed_by_http3(code.0)),
                    };
                    self.inputs.push_back(TransportInput::SessionEnd { code });
                }
                if self.state == State::Handshake {
                    self.inputs.clear(); // QUIC knows why there is no session.
                }
                self.state = State::Over;
                self.deadline = None;
            }
            _ => log::error!("an input that WebTransport does not know"),
        }
    }

    // --- Actions of the session

    fn on_action(&mut self, action: TransportAction) {
        let action = match action {
            TransportAction::CreateUniStream { stream_id, .. } => {
                self.unsent.insert(stream_id, true);
                action
            }
            TransportAction::CreateBidiStream { stream_id, .. } => {
                self.unsent.insert(stream_id, false);
                action
            }
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                if data.is_empty() && !fin {
                    return;
                }
                let is_first = self.unsent.remove(&stream_id);
                let data = match is_first.map(header) {
                    Some(mut header) if data.len() <= SMALL => {
                        header.extend_from_slice(&data);
                        header.freeze()
                    }
                    Some(header) => {
                        self.write(stream_id, header.freeze(), false);
                        data
                    }
                    None => data,
                };
                return self.write(stream_id, data, fin);
            }
            TransportAction::CloseSession { code, reason } => {
                self.inputs.clear();
                match (self.state, self.session) {
                    (State::Open, Some(stream_id)) => {
                        self.write(stream_id, close_capsule(code, reason), true);
                        self.close_later();
                    }
                    (State::Ending(_), _) => self.agree(),
                    _ => self.close_quic(NO_ERROR, ""), // There was no session yet.
                }
                return;
            }
            TransportAction::ResetStream { stream_id, code } => {
                self.unsent.remove(&stream_id);
                let code = to_http3(code);
                TransportAction::ResetStream { stream_id, code }
            }
            TransportAction::StopSending { stream_id, code } => {
                let code = to_http3(code);
                TransportAction::StopSending { stream_id, code }
            }
            TransportAction::SendDatagram(data) => {
                let mut datagram = BytesMut::with_capacity(1 + data.len());
                datagram.put_u8(DATAGRAM_HEADER);
                datagram.extend_from_slice(&data);
                TransportAction::SendDatagram(datagram.freeze())
            }
            action => action,
        };
        self.actions.push_back(action);
    }
}

impl Protocol<Timed<TransportInput>, Timed<TransportAction>, Infallible> for Http3 {
    type Rout = TransportInput;
    type Wout = TransportAction;
    type Eout = Result<Connected, WebTransportError>;
    /// Whatever the peer does is an event, or an input for the session.
    type Error = Infallible;
    type Time = Instant;

    fn handle_read(&mut self, input: Timed<TransportInput>) -> Result<(), Infallible> {
        self.now = input.now;
        let count = self.inputs.len();
        let is_closing = self.state == State::Closing;
        if !self.is_over() {
            self.on_input(input.message);
        }
        if is_closing {
            self.inputs.truncate(count); // The session has ended.
        }
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TransportInput> {
        if self.state == State::Handshake {
            return None;
        }
        if matches!(self.state, State::Open | State::Ending(_)) {
            if let Some(size) = self.max_datagram_size.take() {
                return Some(TransportInput::MaxDatagramSize(size));
            }
            let additional = std::mem::take(&mut self.uni_credit);
            if additional > 0 {
                return Some(TransportInput::UniStreamCredit { additional });
            }
            let additional = std::mem::take(&mut self.bidi_credit);
            if additional > 0 {
                return Some(TransportInput::BidiStreamCredit { additional });
            }
        }
        self.inputs.pop_front()
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) -> Result<(), Infallible> {
        self.now = action.now;
        if !matches!(self.state, State::Closing | State::Over) {
            self.on_action(action.message);
        }
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TransportAction> {
        self.actions.pop_front()
    }

    fn poll_event(&mut self) -> Option<Self::Eout> {
        self.event.take()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Infallible> {
        self.now = now;
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            match self.state {
                State::Handshake => self.fail(NO_ERROR, WebTransportError::TimedOut),
                _ => self.close_quic(NO_ERROR, ""),
            }
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.deadline
    }
}

#[cfg(test)]
#[path = "http3_test.rs"]
mod tests;
