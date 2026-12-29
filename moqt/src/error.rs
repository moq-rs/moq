use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use moqp::{RequestError, ResetStreamErrorCode, SessionCloseErrorCode};

/// Why a call failed, or cannot go on.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A mistake of the caller: the session refused the call.
    #[error(transparent)]
    Api(#[from] moqp::Error),
    #[error("not the URI of a MOQT server: {0}")]
    InvalidUri(&'static str),
    /// The peer said no.
    #[error("the peer refused the request: {} ({:?})", .0.reason_phrase, .0.error_code)]
    Request(RequestError),
    /// It has ended before its end. A stream: it took too long, or the peer does not
    /// want it. A track: the peer has cancelled the subscription.
    #[error("delivery was cancelled ({0:?})")]
    DeliveryCancelled(ResetStreamErrorCode),
    #[error("the {} closed the session ({code:?})", if *by_peer { "peer" } else { "local side" })]
    Closed {
        code: SessionCloseErrorCode,
        by_peer: bool,
    },
    /// There is no connection, or it was lost.
    #[error(transparent)]
    Transport(#[from] TransportError),
}

impl Error {
    /// The session has ended, and in good order.
    pub fn is_no_error(&self) -> bool {
        let no_error = SessionCloseErrorCode::NO_ERROR;
        matches!(self, Self::Closed { code, .. } if *code == no_error)
    }
}

/// Why there is no connection. The error of the library is its `source`.
#[derive(Debug, Clone)]
pub struct TransportError(Arc<dyn StdError + Send + Sync>);

impl TransportError {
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
