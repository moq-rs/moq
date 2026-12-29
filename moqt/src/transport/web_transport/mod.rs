//! WebTransport over HTTP/3, for peers that cannot use QUIC directly, like a browser.
//!
//! The URI of a server is the same as for QUIC, `moqt://host:port/path`. On the way it is an
//! `https` URI (6.2.1), and the version is chosen by the protocols of WebTransport, not by
//! ALPN. For a session, nothing else is different.

#[cfg(feature = "web-transport-quiche")]
pub mod quiche;
#[cfg(feature = "web-transport-quinn")]
pub mod quinn;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Buf, Bytes};
use moqp::{ResetStreamErrorCode, SessionCloseErrorCode, TransportType, Version};
use web_transport_proto::{
    ConnectRequest, Frame, StreamUni, VarInt, error_from_http3, error_to_http3,
};

use super::Connected;
use super::streams::{Later, Library, ReadError, ReceiveStream, SendEnd, SendStream, Streams};
use crate::{AsyncTimer, MoQUri, Runtime, TransportError};

/// The one of HTTP/3.
const ALPN: &str = "h3";

/// How long the peer may take for HTTP/3 and WebTransport.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// HTTP/3 ends a connection with it that has done its work.
const H3_NO_ERROR: u64 = 0x100;

/// The session has the ID of the stream with its CONNECT request. We have one session on each
/// connection, and that is the first request.
const SESSION_ID: VarInt = VarInt::from_u32(0);

// --- The handshake

/// Who begins.
#[derive(Debug)]
enum Side {
    Client(Box<ConnectRequest>),
    Server(Arc<[Version]>),
}

/// What HTTP/3 has settled.
struct Answer<L> {
    library: L,
    version: Option<Version>,
    uri: Option<MoQUri>,
}

/// SETTINGS, and CONNECT with its answer.
struct Handshake<L> {
    runtime: Arc<dyn Runtime>,
    answer: Later<Result<Answer<L>, TransportError>>,
    timer: Pin<Box<dyn AsyncTimer>>,
}

impl<L: Library> Handshake<L> {
    fn new(
        runtime: Arc<dyn Runtime>,
        answer: impl Future<Output = Result<Answer<L>, TransportError>> + Send + 'static,
    ) -> Self {
        let answer = Box::pin(answer);
        let timer = runtime.new_timer(runtime.now() + HANDSHAKE);
        Self {
            runtime,
            answer,
            timer,
        }
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(Connected, Streams<L>), TransportError>> {
        let answer = match self.answer.as_mut().poll(cx) {
            Poll::Ready(answer) => answer?,
            Poll::Pending => {
                ready!(self.timer.as_mut().poll(cx));
                let error = "the peer takes too long for WebTransport";
                return Poll::Ready(Err(TransportError::new(error)));
            }
        };
        let supports_datagrams = answer.library.max_datagram_size().is_some();
        let transport_type = TransportType::WebTransport;
        let mut connected = Connected::new(answer.version, transport_type, supports_datagrams);
        connected.uri = answer.uri;
        let streams = Streams::new(self.runtime.clone(), answer.library);
        Poll::Ready(Ok((connected, streams)))
    }
}

/// The client offers no version of ours, or no URI. There cannot be a session.
fn refused() -> TransportError {
    TransportError::new("the client offers no version of MOQT that we have")
}

/// Offers these versions.
fn request(uri: &MoQUri, versions: &[Version]) -> Result<ConnectRequest, TransportError> {
    let url = format!("https://{}{}", uri.authority(), uri.path());
    let url: url::Url = url.parse().map_err(TransportError::new)?;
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

/// Of a stream that was reset or stopped. A code that is not one of WebTransport comes from
/// HTTP/3 itself, and says nothing to a session.
fn from_http3(code: u64) -> u64 {
    error_from_http3(code).map_or(ResetStreamErrorCode::INTERNAL_ERROR.0, u64::from)
}

/// Of a connection that ended without a word of WebTransport.
fn closed_by_http3(code: u64) -> Option<SessionCloseErrorCode> {
    match error_from_http3(code) {
        Some(code) => Some(SessionCloseErrorCode::new(code.into())),
        None => (code == H3_NO_ERROR).then_some(SessionCloseErrorCode::NO_ERROR),
    }
}

// --- Streams

/// One half of a stream that we have opened.
///
/// The libraries write the header as soon as they open a stream. But we open the next one
/// before the session needs it, and some peers read their streams one after the other: such
/// a peer would wait for the data of that one. So here the header goes out with the first
/// data.
#[derive(Debug)]
struct Opened<S> {
    /// Of QUIC.
    stream: S,
    /// What is left of it.
    header: Bytes,
}

impl<S> Opened<S> {
    fn uni(stream: S) -> Self {
        let mut header = Vec::new();
        StreamUni::WEBTRANSPORT.encode(&mut header);
        SESSION_ID.encode(&mut header);
        let header = header.into();
        Self { stream, header }
    }

    fn bidi(stream: S) -> Self {
        let mut header = Vec::new();
        Frame::WEBTRANSPORT.encode(&mut header);
        SESSION_ID.encode(&mut header);
        let header = header.into();
        Self { stream, header }
    }

    /// The other half: the peer sends no header.
    fn receive(stream: S) -> Self {
        let header = Bytes::new();
        Self { stream, header }
    }
}

fn end_from_http3(end: SendEnd) -> SendEnd {
    match end {
        SendEnd::Stopped(code) => SendEnd::Stopped(from_http3(code)),
        end => end,
    }
}

impl<S: SendStream> SendStream for Opened<S> {
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd> {
        self.stream.poll_end(cx).map(end_from_http3)
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        chunks: &mut [Bytes],
    ) -> Poll<Result<usize, SendEnd>> {
        let written = if self.header.is_empty() {
            ready!(self.stream.poll_write(cx, chunks))
        } else {
            let mut with_header = vec![self.header.clone()];
            with_header.extend_from_slice(chunks);
            ready!(self.stream.poll_write(cx, &mut with_header)).map(|written| {
                let of_header = written.min(self.header.len());
                self.header.advance(of_header);
                written - of_header
            })
        };
        Poll::Ready(written.map_err(end_from_http3))
    }

    fn finish(&mut self) {
        self.stream.finish();
    }

    fn reset(&mut self, code: u64) {
        self.stream.reset(error_to_http3(to_u32(code)));
    }

    fn set_priority(&mut self, number: i32) {
        self.stream.set_priority(number);
    }
}

impl<R: ReceiveStream> ReceiveStream for Opened<R> {
    fn id(&self) -> u64 {
        self.stream.id()
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        let read = ready!(self.stream.poll_read(cx, max_length));
        Poll::Ready(read.map_err(|error| match error {
            ReadError::Reset(code) => ReadError::Reset(from_http3(code)),
            error => error,
        }))
    }

    fn stop(&mut self, code: u64) {
        self.stream.stop(error_to_http3(to_u32(code)));
    }
}

/// One half of any stream.
#[derive(Debug)]
enum Half<O, A> {
    Opened(Opened<O>),
    /// As the library of WebTransport gives it to us.
    Accepted(A),
}

impl<O: SendStream, A: SendStream> SendStream for Half<O, A> {
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<SendEnd> {
        match self {
            Self::Opened(stream) => stream.poll_end(cx),
            Self::Accepted(stream) => stream.poll_end(cx),
        }
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        chunks: &mut [Bytes],
    ) -> Poll<Result<usize, SendEnd>> {
        match self {
            Self::Opened(stream) => stream.poll_write(cx, chunks),
            Self::Accepted(stream) => stream.poll_write(cx, chunks),
        }
    }

    fn finish(&mut self) {
        match self {
            Self::Opened(stream) => stream.finish(),
            Self::Accepted(stream) => stream.finish(),
        }
    }

    fn reset(&mut self, code: u64) {
        match self {
            Self::Opened(stream) => stream.reset(code),
            Self::Accepted(stream) => stream.reset(code),
        }
    }

    fn set_priority(&mut self, number: i32) {
        match self {
            Self::Opened(stream) => stream.set_priority(number),
            Self::Accepted(stream) => stream.set_priority(number),
        }
    }
}

impl<O: ReceiveStream, A: ReceiveStream> ReceiveStream for Half<O, A> {
    fn id(&self) -> u64 {
        match self {
            Self::Opened(stream) => stream.id(),
            Self::Accepted(stream) => stream.id(),
        }
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        max_length: usize,
    ) -> Poll<Result<Option<Bytes>, ReadError>> {
        match self {
            Self::Opened(stream) => stream.poll_read(cx, max_length),
            Self::Accepted(stream) => stream.poll_read(cx, max_length),
        }
    }

    fn stop(&mut self, code: u64) {
        match self {
            Self::Opened(stream) => stream.stop(code),
            Self::Accepted(stream) => stream.stop(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(request.url.as_str(), url);
            assert_eq!(
                super::uri(&request).unwrap().to_string(),
                back.unwrap_or(uri)
            );
        }
    }

    #[test]
    fn the_first_version_of_the_server_wins() {
        use Version::{Draft18, Draft22};
        let uri = "moqt://a.test".parse().unwrap();
        let request = |versions: &[Version]| request(&uri, versions).unwrap();
        assert_eq!(
            request(&[Draft22, Draft18]).protocols,
            ["moqt-22", "moqt-18"]
        );
        for (client, server, chosen) in [
            (
                &[Draft18, Draft22][..],
                &[Draft22, Draft18][..],
                Some(Draft22),
            ),
            (&[Draft18, Draft22], &[Draft18, Draft22], Some(Draft18)),
            (&[Draft18], &[Draft22, Draft18], Some(Draft18)),
            (&[Draft18], &[Draft22], None),
            (&[], &[Draft22], None),
        ] {
            assert_eq!(choose(&request(client), server), chosen);
        }
    }

    #[test]
    fn codes_of_http3_are_not_those_of_the_session() {
        assert_eq!(from_http3(error_to_http3(5)), 5);
        assert_eq!(from_http3(0x10c), ResetStreamErrorCode::INTERNAL_ERROR.0);
        assert_eq!(
            closed_by_http3(error_to_http3(3)),
            Some(SessionCloseErrorCode::new(3))
        );
        assert_eq!(
            closed_by_http3(0x100),
            Some(SessionCloseErrorCode::NO_ERROR)
        );
        assert_eq!(closed_by_http3(0x10e), None);
    }
}
