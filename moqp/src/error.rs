use crate::{MoQPublishError, RequestError, RequestErrorCode, SessionCloseErrorCode};

/// Every local failure in `moqp`: a call that the core refuses. What the peer
/// does wrong is never an `Err`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("the session is closed")]
    Closed,
    #[error("the session is draining")]
    Draining,
    #[error("unknown ID")]
    UnknownId,
    #[error("the ID is in use")]
    IdInUse,
    /// The negotiated version cannot express this.
    #[error("not supported by this version: {0}")]
    NotSupported(&'static str),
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
