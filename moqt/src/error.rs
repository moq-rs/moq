//! The error of the async API.

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use moqp::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use moqp::message::RequestError;

/// Why a call has failed, or a session or a track cannot go on.
///
/// When a session has ended, all calls that wait return [`Closed`](Self::Closed) or
/// [`Transport`](Self::Transport). [`is_no_error`](Self::is_no_error) tells a normal end from the
/// others.
///
/// # Examples
///
/// ```
/// use moqt::Error;
/// use moqt::proto::code::RequestErrorCode;
///
/// fn log(error: &Error) {
///     match error {
///         Error::Request(refused) if refused.error_code == RequestErrorCode::DOES_NOT_EXIST => {
///             println!("there is no such track");
///         }
///         error if error.is_no_error() => println!("the session has ended"),
///         error => println!("something is wrong: {error}"),
///     }
/// }
/// ```
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The session has refused the call, because it does not fit the protocol or the state of the
    /// session. Nothing was sent.
    #[error(transparent)]
    Api(#[from] moqp::Error),
    /// The text is not the URI of a MOQT server.
    #[error("not the URI of a MOQT server: {0}")]
    InvalidUri(&'static str),
    /// The peer has refused the request. The [`RequestError`] says why, and whether to try again.
    #[error("the peer refused the request: {} ({:?})", .0.reason_phrase, .0.error_code)]
    Request(RequestError),
    /// A stream or a track has ended too early.
    ///
    /// For a stream, a delivery timeout has passed, or the peer does not want it. The track goes on
    /// then. For a track, the peer has cancelled the request.
    #[error("delivery was cancelled ({0:?})")]
    DeliveryCancelled(ResetStreamErrorCode),
    /// The session is closed.
    #[error("the {} closed the session ({code:?})", if *by_peer { "peer" } else { "local side" })]
    Closed {
        /// The code with which it was closed.
        code: SessionCloseErrorCode,
        /// Whether the peer has closed it.
        by_peer: bool,
    },
    /// There is no connection, or it was lost.
    #[error(transparent)]
    Transport(#[from] TransportError),
}

impl Error {
    /// Returns `true` if the session has ended in good order, by either side.
    pub fn is_no_error(&self) -> bool {
        let no_error = SessionCloseErrorCode::NO_ERROR;
        matches!(self, Self::Closed { code, .. } if *code == no_error)
    }
}

/// Why there is no connection.
///
/// Each transport has errors of its own. The original one is the
/// [`source`](std::error::Error::source), and can be downcast.
#[derive(Debug, Clone)]
pub struct TransportError(Arc<dyn StdError + Send + Sync>);

impl TransportError {
    /// Wraps the error of a transport.
    pub fn new(error: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        Self(Arc::from(error.into()))
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the connection failed: {}", self.0)
    }
}

impl StdError for TransportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.0)
    }
}
