/// Why there is no session of WebTransport, or not any more: the source of a
/// `TransportError`. If QUIC itself has failed, the source is an error of its library.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebTransportError {
    #[error("the peer speaks no HTTP/3")]
    NoHttp3,
    #[error("the peer has no WebTransport")]
    NotSupported,
    #[error("the server refuses with the HTTP status {status}")]
    Rejected { status: u16 },
    #[error("the client offers no version of MOQT that we have")]
    NoCommonVersion,
    #[error("the client asks for something else: {reason}")]
    WrongRequest { reason: String },
    #[error("the peer takes too long for WebTransport")]
    TimedOut,
    #[error("the peer breaks the rules of HTTP/3: {reason}")]
    BrokenRules { reason: String },
    #[error("the peer has reset the stream of the session")]
    Reset,
}
