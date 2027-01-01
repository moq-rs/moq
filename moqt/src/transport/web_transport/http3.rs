//! HTTP/3 and WebTransport between a QUIC connection and one session, without I/O.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::convert::Infallible;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput, TransportType, Version,
};
use sansio::Protocol;

use super::messages::{self, HeaderError, PeerSettings, Request, Response, frame, stream};
use super::parts::{Broken, Part, Parts, Treat};
use super::{WebTransportError, varint};
use crate::MoQUri;
use crate::transport::Connected;

/// How long the peer may take for HTTP/3 and WebTransport.
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(10);

/// How long the peer may take to see why the session has ended.
pub(crate) const FAREWELL: Duration = Duration::from_secs(1);

/// The same if its QUIC has the reason already.
pub(crate) const SHORT_FAREWELL: Duration = Duration::from_millis(100);

/// Streams and datagrams of the peer can overtake the handshake. So many of each wait for it.
const MAX_EARLY: usize = 16;

/// The reason for the end has at most so many bytes.
const MAX_REASON: usize = 1024;

/// How long we take what QUIC still has when the peer has ended the session. It is there already, so
/// this is for a peer that goes on sending.
pub(crate) const REST: Duration = Duration::from_secs(5);

/// Up to this size, the first data goes into one piece with the header of its stream.
const SMALL: usize = 1024;

/// The session has the ID of the stream with its CONNECT request. We have one session on each
/// connection, and that is the first request.
const SESSION_ID: u64 = 0;

/// In front of each stream of the session: a type of two bytes, and the ID.
const HEADER_LENGTH: usize = 3;

/// In front of each datagram: the ID, divided by 4.
const DATAGRAM_HEADER: u8 = 0;

// The core counts its own streams from 0. These two are ours.
pub(crate) const CONTROL: StreamId = StreamId::Local(u64::MAX);
pub(crate) const REQUEST: StreamId = StreamId::Local(u64::MAX - 1);

/// HTTP/3 ends a connection with it that has done its work.
pub(crate) const NO_ERROR: u64 = 0x100;

/// Other codes of RFC 9114, 8.1, and of WebTransport.
pub(crate) mod code {
    pub(crate) const STREAM_CREATION_ERROR: u64 = 0x103;
    pub(crate) const CLOSED_CRITICAL_STREAM: u64 = 0x104;
    pub(crate) const FRAME_UNEXPECTED: u64 = 0x105;
    pub(crate) const EXCESSIVE_LOAD: u64 = 0x107;
    pub(crate) const SETTINGS_ERROR: u64 = 0x109;
    pub(crate) const REQUEST_REJECTED: u64 = 0x10b;
    pub(crate) const REQUEST_INCOMPLETE: u64 = 0x10d;
    pub(crate) const MESSAGE_ERROR: u64 = 0x10e;
    pub(crate) const QPACK_DECOMPRESSION_FAILED: u64 = 0x200;
    pub(crate) const BUFFERED_STREAM_REJECTED: u64 = 0x3994_bd84;
}

/// HTTP/3 and WebTransport between a connection of QUIC and one session. No I/O here.
///
/// Both sides speak in the messages of the core. Those of QUIC come in with `handle_read`,
/// and what is left for the session comes out of `poll_read`. The actions of the session go
/// into `handle_write`, and come out of `poll_write` for QUIC. `poll_event` says once what the
/// handshake has settled.
#[derive(Debug)]
pub(crate) struct Http3 {
    now: Instant,
    side: Side,
    pub(crate) state: State,
    deadline: Option<Instant>,
    supports_datagrams: bool,
    has_control: bool,
    /// Of the client: QUIC lets it open the stream for its request.
    has_request: bool,
    /// The peer has sent them.
    settings: Option<PeerSettings>,
    /// The stream of the session itself, as soon as there is one.
    pub(crate) session: Option<StreamId>,
    /// The peer has sent its request or its answer.
    has_headers: bool,
    /// The peer has ended the session.
    has_ended: bool,
    /// QUIC of the peer has all that we have to say about the session.
    is_known: bool,
    /// The peer was the first to end the session, so it ends QUIC too.
    has_agreed: bool,
    /// Of the server: it waits for the settings. What is in the frame.
    request: Option<Bytes>,
    frames: Parts,
    capsules: Parts,

    /// Streams that the session does not know. All others are its own.
    pub(crate) others: HashMap<StreamId, Other>,
    /// Streams of the session on which nothing was sent yet, and the header is missing. The
    /// value says whether it has only one direction.
    ///
    /// The header has to wait for the first data. A transport may open streams before the
    /// session needs them, and some peers read their streams one after the other: such a peer
    /// would wait for the data of that one.
    pub(crate) unsent: HashMap<StreamId, bool>,
    /// Streams of the peer that came before the handshake was through.
    early: Vec<StreamId>,
    /// Streams that the session has paused.
    paused: BTreeSet<StreamId>,
    /// The peer has ended the session. After this, we take nothing more of it.
    rest_ends_at: Option<Instant>,
    /// Since then, we read the streams that were paused, whatever the session says.
    reads_rest: bool,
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
pub(crate) enum Side {
    /// It offers these versions.
    Client(Request, Vec<Version>),
    Server(Vec<Version>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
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
pub(crate) enum Other {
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
    let kind = varint::read(&mut bytes)?;
    if kind == type_of_session(is_uni) {
        let session_id = varint::read(&mut bytes)?;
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
    Some(match kind {
        stream::CONTROL => Purpose::Control,
        stream::QPACK_ENCODER | stream::QPACK_DECODER => Purpose::Compression,
        _ => Purpose::Nothing,
    })
}

/// What comes after so many numbers. They may be longer than ours.
fn after(numbers: usize, bytes: &Bytes) -> Bytes {
    let mut rest = &bytes[..];
    for _ in 0..numbers {
        varint::read(&mut rest); // They are there.
    }
    bytes.slice_ref(rest)
}

fn type_of_session(is_uni: bool) -> u64 {
    if is_uni {
        stream::WEB_TRANSPORT
    } else {
        frame::WEB_TRANSPORT
    }
}

fn header(is_uni: bool) -> BytesMut {
    let mut header = BytesMut::with_capacity(HEADER_LENGTH);
    varint::write(&mut header, type_of_session(is_uni));
    varint::write(&mut header, SESSION_ID);
    header
}

// --- The request

/// Offers these versions.
pub(crate) fn request(uri: &MoQUri, versions: &[Version]) -> Result<Request, WebTransportError> {
    let (authority, mut path) = (uri.authority().to_owned(), uri.path().to_owned());
    if !path.starts_with('/') {
        path.insert(0, '/'); // HTTP always has one.
    }
    if !messages::is_uri(&authority, &path) {
        let reason = "the URI has letters that do not belong there".to_owned();
        return Err(WebTransportError::WrongRequest { reason });
    }
    let protocols = versions.iter().map(|version| version.alpn().to_owned());
    Ok(Request {
        authority,
        path,
        protocols: protocols.collect(),
    })
}

/// The first one of ours that the client offers.
fn choose(request: &Request, versions: &[Version]) -> Option<Version> {
    let mut versions = versions.iter().copied();
    versions.find(|version| request.protocols.iter().any(|name| name == version.alpn()))
}

/// What the client wants to have.
pub(crate) fn uri(request: &Request) -> Option<MoQUri> {
    let uri = format!("moqt://{}{}", request.authority, request.path);
    uri.parse().ok()
}

// --- Codes

/// WebTransport has only 32 bits for the codes of an application. All of MOQT fit.
fn to_u32(code: u64) -> u32 {
    u32::try_from(code).unwrap_or(u32::MAX)
}

pub(crate) fn to_http3(code: ResetStreamErrorCode) -> ResetStreamErrorCode {
    ResetStreamErrorCode::new(messages::to_http3(to_u32(code.0)))
}

/// A code that is not one of WebTransport comes from HTTP/3 itself, and says nothing to a
/// session.
fn from_http3(code: ResetStreamErrorCode) -> ResetStreamErrorCode {
    let code = messages::from_http3(code.0);
    code.map_or(ResetStreamErrorCode::INTERNAL_ERROR, |code| {
        ResetStreamErrorCode::new(code.into())
    })
}

/// Of a connection that ended without a word of WebTransport.
fn closed_by_http3(code: u64) -> Option<SessionCloseErrorCode> {
    match messages::from_http3(code) {
        Some(code) => Some(SessionCloseErrorCode::new(code.into())),
        None => (code == NO_ERROR).then_some(SessionCloseErrorCode::NO_ERROR),
    }
}

/// A DATA frame with the capsule.
pub(crate) fn close_capsule(code: SessionCloseErrorCode, reason: &str) -> Bytes {
    let mut length = reason.len().min(MAX_REASON);
    while !reason.is_char_boundary(length) {
        length -= 1;
    }
    messages::close_session(to_u32(code.0), &reason[..length]).into()
}

impl Http3 {
    /// After the handshake of QUIC, on a connection that is for HTTP/3.
    pub(crate) fn new(now: Instant, side: Side, supports_datagrams: bool) -> Self {
        Self {
            now,
            side,
            state: State::Handshake,
            deadline: Some(now + HANDSHAKE),
            supports_datagrams,
            has_control: false,
            has_request: false,
            settings: None,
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
            paused: BTreeSet::new(),
            rest_ends_at: None,
            reads_rest: false,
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
    pub(crate) fn is_over(&self) -> bool {
        self.state == State::Over
    }

    /// Why the session was lost, if QUIC does not know it.
    pub(crate) fn error(&self) -> Option<&WebTransportError> {
        self.error.as_ref()
    }

    /// QUIC has no more input now. Returns whether that changes something.
    pub(crate) fn handle_quiet(&mut self) -> bool {
        let State::Ending(code) = self.state else {
            return false;
        };
        if !self.reads_rest && !self.paused.is_empty() {
            // Nobody has to hold back the peer any more.
            self.reads_rest = true;
            for stream_id in std::mem::take(&mut self.paused) {
                self.set_readable(stream_id, true);
            }
            return true;
        }
        self.end_session(code);
        true
    }

    /// The session has everything now.
    fn end_session(&mut self, code: Option<SessionCloseErrorCode>) {
        self.inputs.push_back(TransportInput::SessionEnd { code });
        self.agree();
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
            State::Open => {
                self.state = State::Ending(code);
                self.rest_ends_at = Some(self.now + REST);
            }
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
        self.write(CONTROL, messages::control_stream().into(), false);
    }

    /// `bytes`: what is in the frame.
    fn on_settings(&mut self, bytes: &[u8]) {
        let settings = match PeerSettings::decode(bytes) {
            Ok(settings) => settings,
            Err(reason) => return self.break_off(code::SETTINGS_ERROR, reason),
        };
        if !settings.has_web_transport {
            return self.fail(NO_ERROR, WebTransportError::NotSupported);
        }
        self.settings = Some(settings);
        self.ask();
        self.answer();
    }

    /// The client needs the settings of the server first.
    fn ask(&mut self) {
        let (Side::Client(request, _), Some(settings)) = (&self.side, self.settings) else {
            return;
        };
        if !self.has_request || self.session.is_some() {
            return;
        }
        let data = request.encode(settings);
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
        if self.settings.is_none() || self.state != State::Handshake {
            return;
        }
        let Some(bytes) = self.request.take() else {
            return;
        };
        let refused = match Request::decode(&bytes) {
            Ok(request) => match (choose(&request, versions), uri(&request)) {
                (Some(version), Some(uri)) => {
                    self.respond(stream_id, 200, Some(version));
                    return self.begin(Some(version), Some(uri));
                }
                (None, _) => WebTransportError::NoCommonVersion,
                (_, None) => WebTransportError::WrongRequest {
                    reason: "its URI is not one of MOQT".to_owned(),
                },
            },
            Err(HeaderError::Compression(_)) => return self.on_wrong_compression(),
            Err(HeaderError::Malformed(reason)) => WebTransportError::WrongRequest {
                reason: reason.to_owned(),
            },
        };
        log::debug!("{refused}");
        self.event = Some(Err(refused.clone()));
        self.error = Some(refused);
        self.respond(stream_id, 400, None);
        self.inputs.clear();
        self.close_later();
    }

    /// Without a version, there is no session, and nothing follows.
    fn respond(&mut self, stream_id: StreamId, status: u16, version: Option<Version>) {
        let protocol = version.map(|version| version.alpn().to_owned());
        let response = Response { status, protocol };
        self.write(stream_id, response.encode().into(), version.is_none());
    }

    fn on_wrong_compression(&mut self) {
        let reason = "the headers cannot be read";
        self.break_off(code::QPACK_DECOMPRESSION_FAILED, reason);
    }

    /// `bytes`: what is in the frame.
    fn on_response(&mut self, bytes: &[u8]) {
        let response = match Response::decode(bytes) {
            Ok(response) => response,
            Err(HeaderError::Compression(_)) => return self.on_wrong_compression(),
            Err(HeaderError::Malformed(reason)) => {
                return self.break_off(code::MESSAGE_ERROR, reason);
            }
        };
        let status = response.status;
        if (100..200).contains(&status) {
            return; // Another one follows.
        }
        self.has_headers = true;
        if !(200..300).contains(&status) {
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
            if let State::Ending(code) = self.state
                && self.rest_ends_at.is_some_and(|end| self.now >= end)
            {
                return self.end_session(code);
            }
            if fin {
                self.paused.remove(&stream_id);
            }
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
                let data = after(2, &bytes);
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
                self.on_control(stream_id, after(1, &bytes), fin);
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
                Side::Server(_) if stream_id == StreamId::Peer(SESSION_ID) => {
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
            let has_settings = self.settings.is_some();
            let part = frames.next(&mut data, |kind| match kind {
                frame::SETTINGS if !has_settings => Treat::Keep,
                frame::SETTINGS | frame::DATA | frame::HEADERS => Treat::Refuse,
                // The settings come first.
                _ if !has_settings && !messages::is_reserved(kind) => Treat::Refuse,
                _ => Treat::Skip,
            });
            match part {
                Ok(Some(Part::Whole(bytes))) => self.on_settings(&bytes),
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
            let part = self.frames.next(&mut data, |kind| match kind {
                frame::HEADERS if !has_headers => Treat::Keep,
                frame::DATA if has_headers => Treat::Pass,
                frame::DATA | frame::SETTINGS => Treat::Refuse,
                _ => Treat::Skip,
            });
            match part {
                Ok(Some(Part::Whole(bytes))) => match self.side {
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
            messages::CLOSE_SESSION => Treat::Keep,
            _ => Treat::Skip,
        };
        while !self.is_over() {
            match self.capsules.next(&mut data, treat) {
                Ok(Some(Part::Whole(bytes))) => match messages::read_close_session(&bytes) {
                    Some((code, reason)) => {
                        log::debug!("the peer closes the session with {code}: {reason:?}");
                        let code = SessionCloseErrorCode::new(code.into());
                        self.on_session_end(Some(code));
                    }
                    None => {
                        let reason = "the capsule for the end cannot be read";
                        return self.break_off(code::MESSAGE_ERROR, reason);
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
                self.paused.remove(&stream_id);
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
        let mut rest = &data[..];
        let session_id = varint::read(&mut rest);
        data.advance(data.len() - rest.len());
        if session_id == Some(u64::from(DATAGRAM_HEADER)) {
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
                        self.write(stream_id, close_capsule(code, &reason), true);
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
            TransportAction::SetReadable { stream_id, enabled } => {
                if self.reads_rest {
                    return;
                }
                if enabled {
                    self.paused.remove(&stream_id);
                } else {
                    self.paused.insert(stream_id);
                }
                action
            }
            TransportAction::StopSending { stream_id, code } => {
                self.paused.remove(&stream_id);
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
