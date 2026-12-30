//! The error of WebTransport.

/// Why there is no session of WebTransport, or not any more: the source of a
/// [`TransportError`](crate::TransportError).
///
/// If QUIC itself has failed, the source is an error of its library instead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebTransportError {
    /// The peer does not speak HTTP/3.
    #[error("the peer speaks no HTTP/3")]
    NoHttp3,
    /// The peer speaks HTTP/3, but not WebTransport.
    #[error("the peer has no WebTransport")]
    NotSupported,
    /// The server has refused the session.
    #[error("the server refuses with the HTTP status {status}")]
    Rejected {
        /// The HTTP status of its answer.
        status: u16,
    },
    /// The client offers no version of MOQT that the server has.
    #[error("the client offers no version of MOQT that we have")]
    NoCommonVersion,
    /// The client has asked for something that is not a session of MOQT.
    #[error("the client asks for something else: {reason}")]
    WrongRequest {
        /// What is wrong with the request.
        reason: String,
    },
    /// The peer has taken too long to begin the session.
    #[error("the peer takes too long for WebTransport")]
    TimedOut,
    /// The peer has broken the rules of HTTP/3.
    #[error("the peer breaks the rules of HTTP/3: {reason}")]
    BrokenRules {
        /// Which rule it was.
        reason: String,
    },
    /// The peer has reset the stream of the session.
    #[error("the peer has reset the stream of the session")]
    Reset,
}
