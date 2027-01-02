//! The error of all calls that can fail, and the one of the decoder.

use crate::MoQPublishError;
use crate::code::{RequestErrorCode, SessionCloseErrorCode};
use crate::message::RequestError;

/// A call that a session, a filter or another part of this crate refuses.
///
/// What the peer does wrong is never an `Error`. The session answers it, or closes, and the
/// application learns about it from an [`Event`](crate::Event).
///
/// What a peer says when it refuses a request is a [`RequestError`]. An `Error` can be turned into
/// one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The session is closed.
    #[error("the session is closed")]
    Closed,
    /// The session takes no new requests, because one of the sides has sent a GOAWAY, or because of
    /// [`Command::Drain`](crate::Command::Drain).
    #[error("the session is draining")]
    Draining,
    /// There is no request or stream with this ID, or it has ended already.
    #[error("unknown ID")]
    UnknownId,
    /// The ID for a new request or a new stream belongs to another one.
    #[error("the ID is in use")]
    IdInUse,
    /// The version of the session cannot express this, or the peer has not said that it takes it.
    #[error("not supported by this version: {0}")]
    NotSupported(&'static str),
    /// A call breaks the rules for publishing.
    #[error(transparent)]
    MoQPublishError(#[from] MoQPublishError),
}

/// For a request that failed before it was sent.
impl From<Error> for RequestError {
    fn from(error: Error) -> Self {
        let code = match error {
            Error::NotSupported(_) => RequestErrorCode::NOT_SUPPORTED,
            _ => RequestErrorCode::INTERNAL_ERROR,
        };
        RequestError::new(code, error.to_string())
    }
}

/// Why received bytes cannot be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// The element is not complete yet.
    Underflow,
    /// Close the session with this.
    Invalid {
        code: SessionCloseErrorCode,
        reason: &'static str,
    },
}

impl ParseError {
    pub(crate) const fn violation(reason: &'static str) -> Self {
        Self::Invalid {
            code: SessionCloseErrorCode::PROTOCOL_VIOLATION,
            reason,
        }
    }

    pub(crate) const fn formatting(reason: &'static str) -> Self {
        Self::Invalid {
            code: SessionCloseErrorCode::KEY_VALUE_FORMATTING_ERROR,
            reason,
        }
    }

    /// For an element of known length: no more bytes will come.
    pub(crate) fn or_too_short(self) -> Self {
        match self {
            Self::Underflow => Self::violation("a field goes past the end"),
            invalid => invalid,
        }
    }
}
